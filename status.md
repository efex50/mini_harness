# Multi-Crate Refactoring & Neovim UI — Çalışma Durumu (`status.md`)

**Tarih:** 2026-12-02  
**Aktif Branch:** `feat/todo-complete`  
**Hedef:** `TODO.md` Faz 1 (`M1`–`M4`) — `ratatui` TUI'yi tamamen devre dışı bırakıp projeyi multi-crate Cargo Workspace yapısına (`harness-core`, `harness-agent`, `worker-lite`, `worker`, `server`, `client` + kök `mini_harness` test facade) dönüştürmek.

---

## 1. Tamamlanan İşler

### A. Planlama & TODO Birleştirme
- `new_todo.md` içeriği `TODO.md` ile birleştirildi:
  - Yeni öncelikli bölüm eklendi: **"Mimari Yeniden Yapılandırma: Multi-Crate Workspace & İzole Neovim Arayüzü (2026-12-02)"** (`M1`–`M4`, `N1`–`N5`, Faz 4 referansı).
  - Eski `ratatui` tabanlı **"OpenCode Tarzı TUI Yeniden Tasarımı (`T1`–`T6`)"** iptal edildi olarak işaretlendi.

### B. Mimari Danışmanlık & Kod Tabanı Denetimi
- **`agy/opus` (`claude-opus-5-5`) mimari danışmanlığı** tamamlandı:
  - Döngüyü kırmak için `fleet/proto.rs` ↔ `acp::callbacks` bağının koparılması, ortak ACP/backend/session/ctl katmanının `harness-agent` lib crate'ine ayrılması, `worker-lite`'ın ayrı crate olarak tutulması (Cargo feature birleşimi sızıntısını önlemek için) ve mevcut 7 entegrasyon testini (`tests/*.rs`, `CARGO_BIN_EXE_mini_harness`) kırmamak için ince bir kök `mini_harness` facade crate'i bırakılması kararlaştırıldı.
- **`flash` kod tabanı denetimi** tamamlandı:
  - `src/repl.rs`'nin `ratatui` kullanmadığı (sadece `crossterm`, `unicode-segmentation`, `unicode-width`, `futures-util` ve `THINKING_EMOJIS`), `fleet/proto.rs` → `acp::callbacks` bağının yalnızca `event_to_json` olduğu, `fleet/worker.rs`'de `shell-pty`'nin zaten feature-gated olduğu ve `worker-lite`'ın `acp` feature'ı kapatılarak sıfır kod tekrarıyla ayrıştırılabileceği doğrulandı.

### C. Aşama A — `ratatui` TUI Temizliği & Core Ayrıştırması (Kod Yazıldı, Derleme Kontrolü Bekliyor)
1. **`ratatui` TUI kaldırıldı (`flash` ajanı):**
   - `src/ui.rs` silindi.
   - `Cargo.toml`: `ratatui` bağımlılığı ve `tui` feature'ı kaldırıldı; `crossterm`, `unicode-segmentation`, `unicode-width`, `futures-util` yalnızca `client` feature'ına taşındı.
   - `src/lib.rs`: `pub mod ui` kaldırıldı, `pub mod repl` `client` feature'ına bağlandı, `pub mod permission;` eklendi.
   - `src/repl.rs`: `THINKING_EMOJIS` sabiti doğrudan `src/repl.rs` içine taşındı (`crate::ui` bağı kaldırıldı).
   - `src/main.rs`: `run_tui` / `tui` gate'leri kaldırıldı; etkileşimli mod varsayılan olarak `run_repl` kullanıyor (`--repl` uyumluluk için no-op olarak korundu).
2. **Core bağımlılık ayrıştırması (`claude/sonnet` — `mini_harness` üzerinden):**
   - `src/permission.rs` oluşturuldu: `PermissionMode` (derive, `parse`, `cycle_next`, `Display` ve birim testi) `src/config.rs`'den bağımsız dosyaya çıkarıldı; `src/config.rs` `pub use crate::permission::PermissionMode;` ile re-export ediyor.
   - `src/fleet/proto.rs` ↔ `src/acp/callbacks.rs` bağı koparıldı: `event_to_json`, `truncate_utf8_bytes` ve `event_to_json_all_variants_and_truncation` testi `src/acp/callbacks.rs`'ye taşındı; `src/fleet/worker.rs` güncellendi.

---

## 2. Kaldığımız Yer (Tam Durma Noktası)

- Aşama A kod değişikliklerinin hemen ardından başlatılan `cargo check --tests` komutu kullanıcı talebiyle durduruldu — **Aşama A henüz derlenip doğrulanmadı**.
- `claude/sonnet` ajanının notuna göre `cargo check --tests` sırasında şu olası ufak derleme uyarıları/hataları kontrol edilmeli:
  - `src/fleet/proto.rs`: kullanılmayan importlar (`json`, `Value`, veya test modülündeki `oneshot`/`PendingPermission`/`PermissionDecision`).
  - `src/acp/callbacks.rs`: taşınan testte `oneshot` / `PendingPermission` / `PermissionDecision` kapsamı.

---

## 3. Devam Edildiğinde İzlenecek Adımlar

### Adım 1 — Aşama A Derleme & Test Doğrulaması
1. `cargo check --tests` çalıştır ve `src/fleet/proto.rs` / `src/acp/callbacks.rs`'deki olası import eksiklerini/uyarılarını düzelt.
2. `cargo test --lib` ile tüm birim testlerinin yeşil olduğunu doğrula.

### Adım 2 — Aşama B: Multi-Crate Cargo Workspace Bölünmesi (`M1`, `M3`, `M4`)
Hedef workspace yapısı (`resolver = "2"`, `edition = "2024"`):
- `crates/harness-core` *(lib)*: `rpc.rs`, `tls.rs`, `permission.rs`, `fleet/{proto,health,identity,redact}.rs`, `tools/{mod,ls,read,edit,search,shell,ignore}.rs` (sıfır ACP/PTY/TUI/HTTP).
- `crates/harness-agent` *(lib)*: `config.rs`, `acp/`, `backends/`, `history.rs`, `settings.rs`, `mcp.rs`, `fleet/ctl.rs`, `tools/{subagent,subagent_pool,fleet,roles}.rs`.
- `crates/worker` *(lib + `worker` bin)*: `fleet/worker.rs` + `fleet/pty.rs`; `default = ["acp", "shell-pty"]`, `acp = ["dep:harness-agent"]` opsiyonel feature'ı ile `default-features = false` modunda sıfır `harness-agent`/ACP/PTY bağımlılığı.
- `crates/worker-lite` *(bin)*: yalnızca `harness-core` + `worker (default-features = false)` bağımlılığı; 3 GB RAM'li VM'ler için ultra hafif worker.
- `crates/server` *(lib + `server` bin)*: `remote.rs`, `fleet/{server,audit,inventory,registry,runbooks,task_history,tokens}.rs`, `admin/*` (`rcgen`, `tokio-tungstenite`, `futures-util`).
- `crates/client` *(lib + `client` bin)*: `session.rs`, `repl.rs` (+ ileride `nvim_bridge.rs`), `crossterm`/`unicode-*`.
- Kök `Cargo.toml` (`[workspace]` + `[workspace.dependencies]` + `mini_harness` facade paketi): mevcut `tests/*.rs` ve `CARGO_BIN_EXE_mini_harness` uyumluluğu.

### Adım 3 — Aşama C: Doğrulama & `TODO.md` Güncellemesi
1. `cargo build --workspace`
2. `cargo test --workspace`
3. `cargo tree -p worker-lite` ile ACP, PTY, `harness-agent`, `ratatui`, `crossterm`, `rcgen`, `tokio-tungstenite` bağımlılıklarının **0** olduğunu doğrula.
4. `TODO.md` içinde `M1`–`M4` maddelerini `[x]` olarak işaretle.

---

## 4. Ajan Delegasyon Notları (Kullanıcı Tercihi)
- Kodlama işleri: `flash` alt ajanları + `mini_harness --backend claude --model sonnet --allow-outside-workspace` (`--allow-outside-workspace` şart: sandbox dışında `cargo` erişimi için).
- Mimari danışma/review: önce `agy/opus` (`--backend agy --model claude-opus-5-5`), limiti biterse `claude/opus`.
