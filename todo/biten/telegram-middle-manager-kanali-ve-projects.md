> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Telegram Middle Manager Kanalı, Proje Yöneticisi Mesaj Yetkisi & `/projects` Yönetimi

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Telegram üzerinden her DM, grup veya forum konusunun bağımsız şekilde belirli bir proje Middle Manager'ına yönlendirilmesi, chat-scoped `telegram_reply` mesaj yetkisi ve klasör-bazlı proje yönetimi.

## Yapılacaklar / Doğrulama

- [x] **Proje Yöneticisi Telegram Mesaj Yetkisi (Chat-Scoped):** Middle Manager ajanları tetiklendikleri Telegram sohbet/kanalına (`OriginRef` kapasitesi üzerinden, `chat_id` görmeden) doğrudan `telegram_reply` ile mesaj/durum bildirimi gönderebilir (`redact_secrets`, rate-limit, subagent izolasyonu, no-markup/no-preview).
- [x] **Sohbet/Kanal Seviyesinde Middle Manager Geçişi:** `ChatTargetStore` (`<data>/telegram/chat_targets.json`, `0600`) ile her DM, grup veya forum konusu bağımsız yönlendirilir; bir sohbetteki geçiş diğer sohbet/kanalları etkilemez, `ProjectGate` ve `ProjectNoteRing` ile `MainAgent` bağlamı korunur.
- [x] **`/projects` Yönetimi & Klasör-Bazlı Proje İsimleri:** `/projects` (`list`, `info`, `use`, `main`, `add`, `remove`, `net`, `podman`) komutu ve `project_naming.rs` ile proje ID'leri klasör adından (`mini_harness`) türetilir, `ProbeSubdir` + step-up + TOCTOU korumasıyla yönetilir.
- **Doğrulama:** `cargo fmt/check`, birim/entegrasyon testleri ve Opus güvenlik denetimi ile doğrulandı.
