# Rol Aday Listesini Main Agent JSON Dosyasına Taşı

- **Durum:** açık
- **Tarih:** 2026-12-13
- **Bağımlılık:** `todo/açık/coder-agy-sonnet-ve-backend-failover-sirasi.md` (rol aday listeleri, `role_candidates`) — o iş ilk sürümde listeyi `settings.json`'dan okuyabilir; bu todo konumu taşır.

## İstenen (kullanıcı, 2026-12-13)

Rol aday listesi (`coder`, `designer`, `fast`, `research` için `backend/model-seviye` girdileri) yerel `settings.json` yerine **Main Agent'ın JSON dosyasında** dursun.

## Tasarım Taslağı

- **Konum:** `<data>/server/main_agent/role_candidates.json` (ör. `~/.config/mini_harness/server/main_agent/role_candidates.json`):
  ```jsonc
  {
    "coder":    ["claude/sonnet-high", "agy/sonnet-high", "agy/hydrogen-xhigh", "codex/sol-high"],
    "designer": ["agy/neon-high", "claude/opus-high", "codex/astra-high"],
    "fast":     ["agy/hydrogen-low", "claude/haiku-medium", "codex/luna-medium"]
  }
  ```
- **Tek doğruluk kaynağı:** Main Agent, Middle Manager, uzak `connect --role` (sunucu tarafı) ve yerel CLI (`mini_harness --role`, aynı makinede veri dizini varsa) bu dosyayı okur. Dosya yoksa: `settings.json` `role_candidates` (geçiş dönemi) → bugünkü varsayılanlar.
- **Dosya kuralları:** 0600, atomik yazım (`.tmp` + rename), bozuksa uyarı + varsayılanlara düş (fail-open seçim, ama hata görünür: `account usage -v`, Web/Telegram durum).
- **Yetki:** dosyayı yalnız insan değiştirir — CLI `/role coder add|remove|move`, Telegram private Admin DM + step-up, Web Admin + step-up. Main Agent LLM'i ve subagent'lar **değiştiremez**: `WorkspaceGuard` yazma reddi (`server/main_agent/role_candidates.json`), Main Agent araç listesinde düzenleme aracı yok.
- **Geçiş:** `settings.json`'da `role_candidates` varsa ve Main Agent dosyası yoksa bir kerelik taşıma önerisi (`mini_harness role migrate`), otomatik silme yok.

## Yapılacaklar / Doğrulama

- [ ] `role_candidates.json` okuyucu/yazıcı (server + harness-agent ortak yol çözümü `harness_core::paths`).
- [ ] Öncelik sırası: Main Agent JSON → `settings.json` → varsayılanlar; testleri.
- [ ] `WorkspaceGuard` yazma reddi + test; Main Agent/subagent erişimsizliği.
- [ ] CLI `/role` komutları dosyaya yazsın; Telegram/Web Admin düzenleme (step-up).
- [ ] `account usage -v` / `-h agent` listenin kaynağını göstersin (`main_agent json` / `settings.json` / varsayılan).
- [ ] Dokümanlar: `crates/server/architecture.md`, `crates/harness-agent/architecture.md`.
