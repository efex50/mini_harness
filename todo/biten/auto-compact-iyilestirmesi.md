> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Auto-Compact İyileştirmesi (Stale / İnaktiflik TTL + Backend-Bağımsız Compact)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Öncesinde Middle Manager (`crates/worker/src/fleet/worker/fleet_task.rs`, `compact_oversized_resume`: `>40` kayıt / `>48K` karakter) yalnızca `claude`/`claude-adapter` için `/compact` gönderiyordu; `MainAgentHub` (`crates/server/src/main_agent/mod.rs`, `maybe_compact`: `>30` turn / `>40K` karakter) ise sadece uzunluğa bakıyordu. İkisinde de zaman/inaktiflik kontrolü yoktu.

## Yapılacaklar / Doğrulama

- [x] Yapılandırılabilir inaktiflik eşiği (örn. 24–48 saat): oturumdaki son kaydın üstünden X saat geçtiyse (prompt cache zaten bayatlamıştır) otomatik sıkıştırma veya özetli taze oturuma geçiş.
- [x] Backend-bağımsız Middle Manager compact: `agy`/`opencode` backend'lerinde de eşik aşılınca veya oturum bayatlayınca kısa checkpoint/özet üretip yeni `session_id` ile devam etme.
- **Doğrulama:** `cargo fmt/check` ve birim/entegrasyon testleri ile doğrulandı.
