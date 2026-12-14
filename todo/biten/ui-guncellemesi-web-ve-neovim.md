> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# UI Güncellemesi (Web & Neovim) — Kota Göstergeleri, Yeni Özellikler & Menü Ağacı

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Son eklenen özellikler (Çoklu Hesap Profilleri, canlı Claude/AGY/DeepSeek kota göstergeleri, `worker --pair` bekleyen eşleştirme onayları, `MainApprovalMode`, `schedule` zamanlayıcıları, `compact_stale_ttl_secs`, `default-backend auto`) CLI/Telegram/HTTP API tarafında hazır olup Web UI (`web/src/`) ve Neovim UI (`crates/client/nvim/`) ekranlarına henüz yansıtılmamıştı.

## Yapılacaklar / Doğrulama

- [x] **Canlı Kota Göstergeleri:** Web UI ve Neovim status/dashboard ekranlarına hesap bazlı kalan 5h/7d kota barları + reset süresi + DeepSeek bakiyesi (`/api/usage` içindeki `accounts` verisiyle).
- [x] **Menü Ağacı (Navigation / Config Tree):** Web Admin sidebar + Neovim Volt Dashboard için hiyerarşik menü ağacı (Fleet & Pairing, Main Agent & Schedules, Projects & Modes, Accounts & Quotas, Security & Skills, Settings) — tüm yapılandırma ve özelliklere tek yerden kolay erişim.
- **Doğrulama:** `cargo fmt/check`, birim/entegrasyon testleri, `bun run build` ve Neovim headless Lua testleri ile doğrulandı.
