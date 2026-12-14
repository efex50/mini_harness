> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Dinamik Rol & Backend Oto-Seçici (`fast` / `coder` / `designer`)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Öncesinde `crates/harness-agent/src/settings.rs` (`default_role_model`) ve `tools/roles.rs` her rol için sabit tek bir `(backend, model, reasoning)` döndürüyordu; bir model kaldırıldığında (örn. `gemini-3.8-flash`) veya bir backend'in hesap kotası dolduğunda elle ayar değiştirmek gerekiyordu.

## Yapılacaklar / Doğrulama

- [x] **Hesap & Kota Bazlı Otomatik Backend Seçimi:** Rol çağrıldığında (`fast`, `coder`, `designer`) yalnızca tek bir varsayılan backend'e bağlı kalmak yerine, aktif/sağlıklı hesap havuzuna (kurulu backend'ler + cooldown/kota durumu + mevcut yük) göre en uygun `(backend, account)` çiftini otomatik seçer; örn. `claude` hesapları kotadaysa otomatik sağlıklı `agy` veya `opencode` hesabına geçer.
- [x] **Canlı Katalog Model Eşleştirme:** Seçilen backend'in ACP `models` listesinden o rol için mevcut en uygun `(model, reasoning)` çiftini öncelikli aday/aile kuralıyla seçer (operatörün `settings.json` override'ı her zaman önceliklidir; ilk aday kaldırıldıysa bir sonraki mevcut modele otomatik düşer).
- **Doğrulama:** `cargo fmt/check` ve birim/entegrasyon testleri ile doğrulandı.
