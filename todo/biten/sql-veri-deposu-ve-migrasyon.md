> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# SQL Veri Deposu ve Şema Migrasyon Sistemi (SQLite / Turso)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-10

## Bağlam

Şu an `mini_harness` sunucu ve proje verileri (`projects.json`, `chat_targets.json`, `telegram_acl.json`, `schedules.json`, `handoffs.json`, `tokens.json`, `registry.json`, vb.) ayrı ayrı düz JSON dosyaları olarak saklanıyor. Yeni alan veya yapı değişikliklerinde güncellemeler arası veri kaybı / uyumsuzluk riskini ortadan kaldırmak, atomik transaction desteği sağlamak ve sürüm yükseltmelerinde şema migrasyonlarını kolaylaştırmak için kalıcı veri katmanının SQL tabanlı (**SQLite** veya **Turso / libSQL**) bir yapıya taşınması gerekiyor.

## Yapılacaklar / Doğrulama

- [x] **Motor Seçimi & Mimari Tasarım:** SQLite (`rusqlite 0.32.1`, `bundled`, WAL modu, `busy_timeout = 5000`, `foreign_keys = ON`, sıfır harici servis) vs Turso (`libsql`) karşılaştırması `docs/sql_store_architecture.md` ADR'si olarak kaydedildi; `0600`/`0700` izinleri, symlink reddi ve `worker-lite` / `worker --no-default-features` tam SQL izolasyonu doğrulandı.
- [x] **Versiyonlu Migrasyon Katmanı (`crates/server/src/db/migrations.rs`):** `schema_migrations` tablosu ile ileri yönlü otomatik migrasyon (`v1`, `v2`) ve yükseltme öncesi otomatik `0600` yedek (`<db>.v<cur>.bak`) mekanizması eklendi.
- [x] **Mevcut JSON → SQL Tek Seferlik İçe Aktarım (`crates/server/src/db/import.rs`):** `projects.json`, `chat_targets.json`, `telegram/acl.json`, `schedules.json`, `handoffs/*.json`, `tokens.json` ve salt-okunur `accounts_mirror` için transaction tabanlı kayıpsız içe aktarım + commit sonrası `.migrated.bak` adlandırma ve idempotent yeniden açılış eklendi (`<data>/accounts/registry.json` asla değiştirilmez).
- [x] **Kademeli Geçiş & Doğrulama:** `ProjectRegistry`, `ChatTargetStore`, `TelegramAcl`, `ScheduleStore`, `Handoff`, `TokenStore` (`TokenStoreInner`/`CliTokenEntry`/`PersistedStore` görünürlük ve `constant_time_eq` değişmezleri korunarak) ve `AuditLog` indeksi `ServerDb` ile entegre edilip sunucu açılışına bağlandı; `cargo test --offline -p server` (471/471), `admin_http_e2e` (30/30), `token_auth_e2e` (4/4), `cargo check --offline -p worker-lite` ve `cargo check --offline -p worker --no-default-features` geçti.
