> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Opus Güvenlik Sertleştirme Notları (Orta / Düşük)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Opus güvenlik denetiminden çıkan orta ve düşük önemdeki sertleştirme kalemleri (bloklayıcı olmayan iyileştirmeler).

## Yapılacaklar / Doğrulama

- [x] `crates/server/src/main_agent/workflow.rs`: `data_block` kaçışını büyük/küçük harf duyarsız yap; `PromptMain` (`Adopted`) için idle bekleme ekle ve `adopt()` takip handoff'una ebeveyn `reply_chat_id` değerini aktar.
- [x] `crates/server/src/main_agent/mod.rs`: `MainApprovalMode::AutoAll` için opsiyonel TTL veya restart sonrası `Ask`'a sıfırlama.
- [x] `crates/server/src/telegram/media.rs`: `unsupported_note` içinde `mime` alanını `[A-Za-z0-9/+.-]` ve uzunluk tavanıyla sanitize et.
- [x] `crates/server/src/main_agent/schedule.rs`: zamanlayıcı tetiklendiğinde oluşturan token'ın iptal edilip edilmediğini yeniden doğrula ve `schedule.cancel` için sahiplik kontrolü ekle.
- [x] `crates/harness-core/src/tools/shell.rs` & `crates/harness-agent/src/skills/discover.rs`: `--ro-bind` öncesi `.mini_harness/{,manager/}skills` dizinlerini ön-oluştur; `changed_since_index == true` iken `Repo`-tier `skill_read` reddet.
- **Doğrulama:** `cargo fmt/check`, birim/entegrasyon testleri ve Opus güvenlik denetimi ile doğrulandı.
