> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Hesap Önceliği (`priority`) ve Canlı Kota Bazlı Seçim (`highest_quota`)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Öncesinde `AccountStrategy::Failover` (`crates/harness-agent/src/accounts/router.rs`) hesapları `registry.json` (`BTreeMap`) alfabetik sırasına göre seçiyordu; `least_loaded` ve `round_robin` ise canlı kota yüzdesine değil yerel yüke bakıyordu.

## Yapılacaklar / Doğrulama

- [x] `Account` içine `#[serde(default = "default_priority")] pub priority: i32` (küçük sayı = yüksek öncelik, varsayılan `100`) + CLI `mini_harness account priority <name> <n>` + Telegram `/accounts priority <name> <n>` eklenerek `failover` sırasının isimden bağımsız kontrol edilmesi (ör. A kotası bitmeden B'ye geçilmemesi).
- [x] `AccountStrategy::HighestQuota` stratejisi: `QuotaBucket` verisini (Claude OAuth 5h/7d + AGY `agy usage` 5h/7d, kısa TTL önbellekli) okuyarak yeni oturumlar için kalan kotası en yüksek sağlıklı hesabın seçilmesi (sticky session korunarak).
- **Doğrulama:** `cargo fmt/check` ve birim/entegrasyon testleri ile doğrulandı.
