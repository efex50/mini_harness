> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Faz 4d — Eşleştirme Kodu (`worker --pair`)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Öncesinde yeni worker kurulumu `ProvisionBroker` üzerinden aktivasyon token'ı claim ederek yapılıyordu (`crates/server/src/provision.rs`). Telegram'dan tamamen sırsız kurulum yapılabilmesi hedeflendi.

## Yapılacaklar / Doğrulama

- [x] Device-code tarzı `worker --pair` kaydı (kısa kod + host-key parmak izi onayı, kimlik bilgisinin doğrudan worker TLS hattından iletilmesi).
- **Doğrulama:** `cargo fmt/check`, birim/entegrasyon testleri ve güvenlik denetimi ile doğrulandı.
