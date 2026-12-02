# Multi-Crate Refactoring & Neovim UI — Devir ve Çalışma Durumu (`status.md`)

**Tarih:** 2026-12-02  
**Aktif Branch:** `feat/todo-complete` (origin'e pushlandı)  
**Hedef:** `TODO.md` Faz 1 (`M1`–`M4`) — `ratatui` TUI'yi tamamen devre dışı bırakıp projeyi multi-crate Cargo Workspace yapısına (`harness-core`, `harness-agent`, `worker`, `worker-lite`, `server`, `client` + kök `mini_harness` test facade) dönüştürmek.

> Bu dosya, projeyi sunucuda sıfır bağlamla devralacak yeni ajan oturumu için tüm mimari kararları, kod tabanı bulgularını, mevcut durumu ve adım adım devam planını içerir.

---

## 1. Tamamlanan İşler

### A. Planlama & TODO Birleştirme
- `new_todo.md` içeriği `TODO.md` ile birleştirildi:
  - Yeni öncelikli bölüm eklendi: **"Mimari Yeniden Yapılandırma: Multi-Crate Workspace & İzole Neovim Arayüzü (2026-12-02)"** (`M1`–`M4`, `N1`–`N5`, Faz 4 referansı).
  - Eski `ratatui` tabanlı **"OpenCode Tarzı TUI Yeniden Tasarımı (`T1`–`T6`)"** ve `docs/opencode_tui_plan.md` iptal edildi.

### B. Aşama A — `ratatui` TUI Temizliği & Core Ayrıştırması (Kod Yazıldı, Derleme Kontrolü Bekliyor)
1. **`ratatui` TUI kaldırıldı (`flash` ajanı):**
   - `src/ui.rs` silindi.
   - `Cargo.toml`: `ratatui` bağımlılığı ve `tui` feature'ı kaldırıldı; `crossterm`, `unicode-segmentation`, `unicode-width`, `futures-util` `client` feature'ına taşındı.
   - `src/lib.rs`: `pub mod ui` kaldırıldı, `pub mod repl` `client` feature'ına bağlandı, `pub mod permission;` eklendi.
   - `src/repl.rs`: `THINKING_EMOJIS` sabiti doğrudan `src/repl.rs` içine taşındı (`crate::ui` bağı kaldırıldı).
   - `src/main.rs`: `run_tui` / `tui` gate'leri kaldırıldı; etkileşimli mod varsayılan olarak `run_repl` kullanıyor (`--repl` uyumluluk için no-op olarak korundu).
2. **Core bağımlılık ayrıştırması (`claude/sonnet` — `mini_harness` üzerinden):**
   - `src/permission.rs` oluşturuldu: `PermissionMode` (derive, `parse`, `cycle_next`, `Display` ve birim testi) `src/config.rs`'den çıkarıldı; `src/config.rs` `pub use crate::permission::PermissionMode;` ile re-export ediyor.
   - `src/fleet/proto.rs` ↔ `src/acp/callbacks.rs` bağı koparıldı: `event_to_json`, `truncate_utf8_bytes` ve `event_to_json_all_variants_and_truncation` testi `src/acp/callbacks.rs`'ye taşındı; `src/fleet/worker.rs` güncellendi.

---

## 2. Kritik Kod Tabanı Bulguları (Sunucuda Tekrar Taramaya Gerek Yok)

### 2.1. Çapraz Modül Bağımlılık Grafiği (Önemli Bağlar)
- **`src/rpc.rs` → `fleet::proto`:** `src/rpc.rs:167` içinde `crate::fleet::proto::read_line_capped` çağırıyor → ikisi de `harness-core` içinde olacağından sorun yok.
- **`src/fleet/proto.rs` → `fleet::health`:** `WorkerHealth` kullanıyor → `fleet/health.rs` de `harness-core` içinde olacak (sıfır dış bağımlılık, `/proc` okuyor).
- **`src/fleet/proto.rs` → `acp::callbacks`:** Aşama A'da **koparıldı** (`event_to_json` taşındı).
- **`src/fleet/tokens.rs` → `tools::HARNESS_TOOL_NAMES`:** `HARNESS_TOOL_NAMES` sabiti `harness-core::tools` içinde tutulmalı (veya `subagent`/`fleet` adlarını da kapsayan statik liste olarak korunmalı).
- **`src/admin/tools.rs` → `mcp::run_mcp_proxy_stdio_with_schemas`:** `server` crate'i `harness-agent` (`mcp.rs`) üzerinden erişecek.
- **`src/admin/agent.rs`, `src/admin/api.rs`, `src/admin/bulk.rs`, `src/remote.rs`:** `acp::types`, `backends`, `config`, `fleet::ctl` kullanıyor → `server` crate'i `harness-core` + `harness-agent` bağımlılığı alacak.
- **`src/tools/mod.rs` ayrımı (KRİTİK):**
  - Core araçlar (`ls`, `read`, `edit`, `search`, `shell`, `ignore`) + `WorkspaceGuard`, `ToolOutput`, `ContentHasher` → **`harness-core`**.
  - Ajan araçları (`subagent`, `subagent_pool`, `fleet`, `roles`) `acp`, `backends`, `settings`, `history`, `fleet::ctl` bağımlı → **`harness-agent`**.
  - Şu an `src/tools/mod.rs` içinde `tool_schemas()` (satır 444–631) ve `execute_tool` / `execute_tool_with_context` / `execute_tool_full` (satır 635–744) doğrudan `subagent` ve `fleet` modüllerini çağırıyor, ayrıca `pub use subagent::{AdvisorRuntime, RemoteSubagentTarget};` yapıyor.
  - **Çözüm:** `harness-core::tools` içinde `core_tool_schemas()` ve `execute_core_tool()` tanımla; `harness-agent::tools` bunu re-export edip üzerine `subagent` + `fleet` şemalarını ve `execute_tool_full(...)` yönlendirmesini eklesin.
- **`src/fleet/worker.rs` ayrımı (KRİTİK — ~5.300 satır, kod tekrarı yapma):**
  - `shell-pty` (`fleet/pty.rs`): Zaten `#[cfg(all(unix, feature = "shell-pty"))]` ile temiz şekilde ayrılmış.
  - `acp` kullanımları:
    1. `WorkerRuntime::direct_handler: Arc<CallbackHandler>` (satır 317, 457–482, `handle_tool_call` satır 1285–1288): Yalnızca `harness/tool_call` için kullanılıyor! `acp` feature'ı kapalıyken (`worker-lite`) doğrudan `harness_core::tools::execute_core_tool` + `PermissionMode` kontrolüyle çalışabilir, `CallbackHandler`'a gerek yok.
    2. `execute_fleet_task` (`fleet/run_task`, satır 2528–2746) ve `select_remote_permission_decision` / `handle_remote_permission_prompt` (satır 2752–2814): Sadece `acp` feature'ı açıkken derlenecek; `worker-lite`'ta `fleet/run_task` "not supported by worker-lite" hatası dönecek ve `caps.prompt = false` olacak.
  - `history` kullanımları (`sessions/list`, `sessions/history`, satır 840–937, 2254–2480): Sadece `acp` feature'ı açıkken derlenecek (`worker-lite`'ta `caps.sessions = false`).
  - `config` kullanımları: `PermissionMode` artık `harness-core`'da (`permission.rs`); `BackendPreset`/`HarnessConfig`/`parse_backend_name` sadece `execute_fleet_task` içinde kullanılıyor (`acp` feature'ı altında kalır).
- **`src/repl.rs` bağımlılıkları:**
  - `ratatui` kullanmıyor; yalnızca `crossterm` (`EventStream`, raw mode, bracketed paste, `terminal::size()`), `unicode-segmentation`, `unicode-width` ve `futures-util` kullanıyor. Bunlar sadece `crates/client` içinde kalacak (core/agent/worker/worker-lite/server'a sızmayacak).
- **`src/main.rs` içindeki gate'siz bağımlılıklar (bölünürken dikkat):**
  - `tools::subagent_pool::shutdown_session_pool()` (satır 876, 1202, 1211)
  - `Commands::Tool(ToolCli)` içinde `ToolSubcommand::Subagent` (satır 827–850, 1549–1592)
  - `Commands::McpServe`, `Commands::McpProxy`, `Commands::Settings` şu an gate'siz.
- **Entegrasyon testleri (`tests/*.rs`):**
  - 7 dosya (`admin_agent`, `admin_http_e2e`, `e2e_acp_and_remote`, `e2e_fleet`, `e2e_fleet_files`, `e2e_tls_and_fleet_tool`, `token_auth_e2e`) `mini_harness::*` import ediyor ve `env!("CARGO_BIN_EXE_mini_harness")` ile binary başlatıyor.

---

## 3. `agy/opus` Mimari Danışmanlık Kararları

1. **`harness-core` üzerine opsiyonel `acp` feature'ı EKLEME:** Cargo workspace build'de feature unification yapar; ayrı crate sınırları (`harness-core` vs `harness-agent`, `worker-lite` vs `worker`) sızıntıyı kesin olarak engeller.
2. **İki ortak lib crate + 4 binary crate + kök test facade:**
   - `crates/harness-core` *(lib)*: `rpc`, `tls`, `permission`, `fleet/{proto,health,identity,redact}`, `tools/{mod,ls,read,edit,search,shell,ignore}` (sıfır ACP/PTY/TUI/HTTP).
   - `crates/harness-agent` *(lib)*: `harness-core` + `config`, `acp/`, `backends/`, `history`, `settings`, `mcp`, `fleet/ctl`, `tools/{mod,roles,subagent,subagent_pool,fleet}`.
   - `crates/worker` *(lib + `worker` bin)*: `default = ["acp", "shell-pty"]`, `acp = ["dep:harness-agent"]`, `shell-pty = []` (Unix `libc`). `[[bin]] name = "worker" required-features = ["acp"]`.
   - `crates/worker-lite` *(bin)*: `harness-core` + `worker = { path = "../worker", default-features = false }`. Bu sayede 5.300 satırlık `worker.rs` kopyalanmadan `cargo build -p worker-lite` / `cargo tree -p worker-lite` çıktısında **0** `harness-agent`, **0** ACP, **0** PTY, **0** TUI olur!
   - `crates/server` *(lib + `server` bin)*: `harness-core`, `harness-agent`, `rcgen`, `tokio-tungstenite`, `futures-util`; `remote.rs`, `fleet/{server,audit,inventory,registry,runbooks,task_history,tokens}.rs`, `admin/*`.
   - `crates/client` *(lib + `client` bin)*: `harness-core`, `harness-agent`, `crossterm`, `futures-util`, `unicode-segmentation`, `unicode-width`; `session.rs`, `repl.rs` (ve ileride Faz 2/3'te `nvim_bridge.rs` + gömülü Lua).
   - **Kök `mini_harness` paketi (`publish = false`):** `Cargo.toml` `[workspace]` + `[workspace.dependencies]` + ince facade (`lib.rs` re-exportları + `main.rs` alt komut yönlendirmesi). Mevcut 7 `tests/*.rs` dosyası ve `CARGO_BIN_EXE_mini_harness` tek satır bozulmadan çalışmaya devam eder.
3. **CI / Doğrulama Kuralı:**
   ```bash
   cargo tree -p worker-lite -e normal | grep -E 'harness-agent|ratatui|crossterm|rcgen|tokio-tungstenite'
   ```
   çıktısı **tamamen boş** olmalı.

---

## 4. Kaldığımız Yer (Tam Durma Noktası)

- Aşama A kod değişikliklerinin ardından başlatılan `cargo check --tests` komutu durduruldu — **Aşama A henüz derlenip doğrulanmadı**.
- `claude/sonnet` ajanının notu:
  - `src/fleet/proto.rs` içinde kullanılmayan importlar kalmış olabilir (`json`, `Value`, veya test modülünde `oneshot`/`PendingPermission`/`PermissionDecision`).
  - `src/acp/callbacks.rs` içine taşınan `event_to_json_all_variants_and_truncation` testinde `oneshot` / `PendingPermission` / `PermissionDecision` import kapsamı kontrol edilmeli.

---

## 5. Sunucuda Devam Etme Adımları

1. **Aşama A Doğrulaması:**
   - `cargo check --tests` çalıştır, `src/fleet/proto.rs` ve `src/acp/callbacks.rs`'deki import/uyarıları düzelt.
   - `cargo test --lib` ile tüm birim testlerinin geçtiğini doğrula.
2. **Aşama B — Workspace Bölünmesi (`M1`, `M3`, `M4`):**
   - Önce `crates/harness-core` ve `crates/harness-agent`'ı çıkar, kök `Cargo.toml`'u `[workspace]` + `[workspace.dependencies]` yap, kök `src/lib.rs` re-exportlarıyla `cargo test --lib` yeşil olsun.
   - Sonra `crates/worker` (`acp`/`shell-pty` opsiyonel feature'larıyla) + `crates/worker-lite` (`default-features = false`), `crates/server`, `crates/client` crate'lerini çıkar ve kök `mini_harness` facade'ına bağla.
3. **Aşama C — Son Doğrulama & `TODO.md`:**
   - `cargo build --workspace`
   - `cargo test --workspace`
   - `cargo build -p worker-lite` ve `cargo tree -p worker-lite -e normal` ile izolasyonu doğrula.
   - `TODO.md` içinde `M1`–`M4` maddelerini `[x]` olarak işaretle.

---

## 6. Kullanıcı Delegasyon Tercihleri & Ortam Notları
- **Kodlama işleri:** `flash` alt ajanlarına ve `mini_harness` üzerinden `claude/sonnet`'a devredilmeli.
- **`mini_harness` ile `claude/sonnet` çalıştırırken ÖNEMLİ:** Sandbox içinden `cargo` erişilebilmesi için mutlaka `--allow-outside-workspace` bayrağı ekle (aksi halde bwrap `/home`'u gizlediği için `cargo` bulunamıyor):
  ```bash
  mini_harness --backend claude --model sonnet --permission auto-all --allow-outside-workspace --no-history -p "..."
  ```
- **Mimari danışma / review:** Önce `agy/opus` (`--backend agy --model claude-opus-5-5`), limiti biterse `claude/opus` (`--backend claude --model opus`).
