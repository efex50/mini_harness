# Tek Komut Doğrulama Kapısı (`scripts/gate.sh`) + `cargo-nextest` — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-16

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam

`AGENTS.md` §5 kapıları bugün elle sırayla çalıştırılıyor: `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo check -p worker --no-default-features`, `cargo check -p worker-lite`, `cargo test --workspace`, UI değiştiyse headless nvim testleri, doküman değiştiyse `mini_harness docs check`. Ayrıca commit öncesi `opencode.json` `$schema` satırı temizleniyor.

## Fikir

- `scripts/gate.sh [--quick|--full] [-p <crate>]`: kapıları sırayla çalıştırır, ilk hatada durur, sonunda tek satır özet (`fmt ok · check ok · tests 2243/0 · nvim 99/0 · docs 0 err`). Yeni bağımlılık yok.
- İsteğe bağlı `cargo-nextest`: test başına zaman aşımı (`slow-timeout`/`terminate-after`) ile takılan testleri (örn. flaky `e2e_fleet_files`) öldürür, retry ile flaky testleri işaretler; `--no-fail-fast` özetini düzgün verir.
- İleride: aynı script CI (GitHub Actions) işinde de kullanılabilir.

## Açık sorular

- nextest host'a kurulacak mı (yeni araç bağımlılığı)?
- nvim ve docs check kapıları değişen dosyalara göre otomatik mi tetiklensin?
