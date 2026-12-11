# Büke (`efeengine/crates/buke`) + `efevm` Dinamik Komut / Mod Sistemi — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-09

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam

Sunucuyu yeniden derlemeden / restart etmeden yeni Telegram `/komut` ve olay-tabanlı (`@command`, `@event`) otomasyonlar ekleyebilen, kendi kendini evrimleştirebilen güvenli eklenti mimarisi.

## Yapılacaklar / Tasarım Notları (Yalnızca Onay Sonrası)

- [ ] **Kaynak:** `/home/efe/remote-builds/efeengine/crates/{buke,efevm,efemod}` (`efevm` tek bağımlılık `crc32fast`, saf Rust, ham pointer / FS / ağ / `env` erişimi yok, yakıt + bellek kotalı).
- [ ] **Güvenlik Sınırları:** Yalnızca `crates/server` tarafında çalışır (`worker-lite` tamamen izole); `.buke` modülleri `<data>/main_agent/mods/` altında yalnızca insan onayı + SHA-256 sabitleme ile aktif olur; yalnızca açıkça bağlanan `harness.*` host API'lerini çağırabilir (sunucu sırlarına/dosyalarına fiziksel erişim imkânsız); yerleşik çekirdek komutlar (`/status`, `/approvals`, `/cancel`, `/mode`) ezilemez.
- [ ] **Otomatik Menü:** Onaylanan `@command` modülleri derlenip belleğe alındığında Telegram'a otomatik `setMyCommands` senkronu yapılır.
