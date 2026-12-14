# Clap Builder ile Dinamik Araç Alt Komutları (Astra'nın S2 Önerisi) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-14
- **İlgili:** `todo/açık/repo-omurga-redesign.md` (S2/S4 clap kararı)

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden tasarım, kodlama veya bağımlılık ekleme yapılmaz.

## Bağlam

Repo omurga redesign'ında CLI araç alt komutlarının (`mini_harness tool read|ls|edit|search|shell …`) tek kaynaktan türetilmesi için iki yol önerildi. Kullanıcı 2026-12-14'te **Neon'un yolunu** seçti: aynı `ReadArgs`/`LsArgs`/… struct'ı `harness-core` içinde `#[derive(clap::Args, serde::Deserialize, schemars::JsonSchema)]` taşır ve `src/main.rs` bunu `#[command(flatten)]` ile kullanır. Bu dosya, seçilmeyen **Astra'nın yolunu** ileride gerekirse diye saklar.

## Astra'nın Önerisi

- Üst düzey CLI'da clap `derive` kalır; yalnız workspace araç alt ağacı (`tool …`) çalışma anında `WorkspaceToolDescriptor` kayıtlarından **clap builder API** ile (`clap::Command::new(desc.id).args(...)`) üretilir.
- CLI anlamının JSON araç argümanından farklı olduğu yerlerde **açık argüman adaptörleri** kullanılır. Bugünkü farklar (`src/main.rs:1965–2008`):
  - `read`: CLI `max_line_chars` vermez;
  - `edit`: CLI `create_if_missing`'i açıkça ayarlar;
  - `shell`: CLI argümanları birleştirir ve saniyeyi milisaniyeye çevirir.
- Artısı: yeni araç için `src/main.rs`'e hiç dokunulmaz; CLI ergonomisi araç başına adaptörle korunur.
- Eksisi: derive'ın tip güvenliği ve `--help` kalitesi builder'da elle kurulmalı; descriptor'a CLI'a özgü meta (konumsal argüman, kısa bayrak, takma ad) eklemek gerekir.

## Ne Zaman Geri Dönülür

Neon yolunda (S4 `read` pilotu) bir alanın CLI, serde ve JSON Schema arasında tek struct'ta paylaşılamadığı ve `#[arg]` / `#[serde]` öznitelikleriyle çözülemediği durumlar çoğalırsa, o araçlar için Astra'nın adaptör yaklaşımı değerlendirilir.
