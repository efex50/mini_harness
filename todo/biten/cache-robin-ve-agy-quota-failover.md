> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# `cache_robin` Hesap Seçim Stratejisi & `agy` In-Band Kota Failover

- **Durum:** tamamlandı
- **Tarih:** 2026-12-10

## Bağlam

1. **`cache_robin` (önbellek dostu round-robin):** Mevcut `round_robin` aynı projede çalışan ardışık/paralel oturumları farklı hesaplara dağıtarak prompt cache isabet oranını düşürüyor. Opus tasarımına göre:
   - Afinite anahtarı: `k = "{family}:{model_class}:{fnv1a64(canonical(project_root))}"` (ebeveyn oturumu varsa subagent doğrudan ebeveyn hesabını alır).
   - `TTL = 300s` (kayan pencere) veya aktif kira varken yapışkan; soğuk/yeni anahtarlar `RR_next` ile adil dağıtılır.
   - Geçici aşırı yükte (`cap = max(4, ⌈1.25 · (L+1) / n⌉)`) bağ bozulmaz, taşan işler deterministik Rendezvous hash (`argmax h(k‖a)`) ile hep aynı ikincil hesaba gider.
   - `429` / cooldown / `quota < 10%` durumunda kalıcı göç yapılır.
2. **`agy` in-band kota uyarısı bug'ı:** `agy acp`, üçüncü parti model kotası dolduğunda hata yerine normal asistan yanıtı (exit 0) olarak `⚠ Third-party quota reached...` döndüğü için `oneshot.rs` kota hatasını algılayıp diğer `agy` hesaplarına veya `--fallback` hedefine geçemiyor.

## Yapılacaklar / Doğrulama

- [x] **`crates/harness-agent/src/accounts/mod.rs` & `router.rs`:** `State.affinity` (`#[serde(default)]`), `AccountStrategy::CacheRobin` (`sticky_robin` alias), `AffinityHint`, `CacheRobinTuning`, `fnv1a64`, `model_class`, `AFFINITY_LIVE` ve Rendezvous taşma + TTL GC implementasyonu.
- [x] **`crates/harness-agent/src/settings.rs` & UI:** `cache_robin` stratejisi `settings.rs`, Neovim Ayarlar sekmesi (`nvim_bridge/settings.rs`, `settings_model.lua`), REPL (`repl/suggestions.rs`, `repl/local_cmds.rs`) ve Web UI seçicisine (`AccountsView.vue` + `GET/PATCH /api/accounts[/strategy]`) eklendi.
- [x] **`crates/harness-agent/src/oneshot.rs`:** `in_band_quota_warning` ile `agy` çıktısı `⚠` ile başlayıp `is_quota_error(&answer)` eşleştiğinde kota hatası olarak sınıflandırılıp cooldown + sonraki sağlıklı `agy` hesabı / `--fallback` geçişi eklendi.
- [x] **Testler:** `cargo test --offline -p harness-agent` (345/345 geçti), `cargo test --offline -p client` (148/148 geçti), `cargo test --offline -p server` (471/471 geçti), `cd web && bun run build` başarılı.
