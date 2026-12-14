> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Yeni Dokümantasyon Şeması: Kodun Yanında `ARCHITECTURE.md` + `API.md` + Alt Modül `ARCH.md`

- **Durum:** tamamlandı (2026-12-14; 4. adım fikir dosyasında)
- **Tarih:** 2026-12-12
- **İlgili:** `todo/fikir/modul-karti-ve-sub-manager-hafizasi.md` (sub-manager hafızası bu şemanın üstüne kurulacak), `docs/research/modul-karti-sub-manager-tasarimi.md` (Revizyon 1)

## Bağlam

Kullanıcı (2026-12-12): ayrı bir kart dizini (`.mini_harness/modules/`) yerine **genel amaçlı, kodun yanında duran dokümanlar** kullanılsın. Bunun iki amacı var:
1. İnsanlar ve ajanlar için kalıcı mimari hafıza. Sub-manager'lar projeyi yeniden öğrenmek zorunda kalmaz.
2. Main Agent bu dokümanlara bilgi bankası üzerinden erişir.

Bugünkü `crates/*/architecture.md` dosyaları toplam ~233 KiB. `server` 43 KiB, `harness-agent` 36 KiB, `client` 33 KiB, `harness-core` 30 KiB. Bu boyut bir ajanın bağlamı için çok büyük; ayrıca genel bakış, API ve iç ayrıntılar aynı dosyada karışık duruyor.

## Şema

```
<crate>/
  ARCHITECTURE.md   # genel bakış: amaç, sınırlar, katmanlar, değişmezler, kararlar + gerekçe, tuzaklar (≤ ~8 KiB)
  API.md            # sözleşme: dışa açık API + aldığı/döndürdüğü tipler (aşağıya bak)
  src/<büyük-modül>/
    ARCH.md         # yalnızca büyük ve dallanan modüllerde: alt-mimari, iç akış, kilit sırası, tuzaklar
```

- **Yer: kodun yanında**, `/docs` altında değil. Kod ve doküman aynı commit'te değişir, dosya taşınınca kopmaz. İsimler değişebilir; alt modülde `README.md` de bir seçenek.
- **Sahiplik konumdan türer:** bir doküman bulunduğu klasörü ve alt klasörlerini kapsar; kendi `ARCH.md` dosyası olan alt klasör hariç. Ayrı bir `paths` listesi tutulmaz. Bu ağaç ileride sub-manager hiyerarşisi ve yazma sınırı (WriteFence) olacak.
- **Tazelik:** her dosyanın başında `<!-- synced_at: <git sha> -->`. Dokümanın kapsadığı klasörde `synced_at..HEAD` arasında değişiklik varsa doküman bayattır.
- **İndeks elle tutulmaz:** doküman ağacından otomatik çıkarılır. Bilgi bankası slug'ı dosya yoludur.
- **Güvenlik:** dokümanlar her zaman güvenilmeyen veri sayılır (`<data>` bloğu, `</data` kaçışı) ve hiçbir yetki vermez. Sır içeremez.

### `API.md` içeriği (kullanıcı şartı)

Yalnızca dışa açılan öğelerin listesi yetmez. **Fonksiyonların ve metodların aldığı ve döndürdüğü struct, enum ve trait'ler de yer almalı.** Bu, tip başka bir crate'te ya da modülde tanımlı olsa da geçerlidir; o durumda tanımın yerine bağlantı verilir. Böylece sözleşme tek dosyadan okunabilir:

- **Dışa açık öğeler:** `pub` fonksiyon, struct, enum, trait ve sabitler, imzalarıyla birlikte. Ayrıca RPC metodları, HTTP uçları, MCP araç şemaları ve CLI bayrakları; hangileri o modül için geçerliyse.
- **Parametre ve dönüş tipleri:** fonksiyonların aldığı ve döndürdüğü struct ve enum'ların alanları ya da varyantları; kısa, yalnızca sözleşme açısından önemli olanlar. Tip başka yerde tanımlıysa `→ crates/x/API.md#Tip` bağlantısı.
- **Trait'ler:** bu modülün beklediği trait'ler (generic sınırlar, `impl Trait` / `dyn Trait` parametreleri) ve sağladığı trait implementasyonları. Gerekli metodlar ve varsayılan davranış.
- **Hata tipleri:** hangi koşulda hangi hatanın döndüğü.
- **Değişmezler ve ön koşullar:** çağıran tarafın uyması gerekenler (kilit sırası, `cfg`, feature bayrakları, async ve `Send` gereksinimleri).
- **Kararlılık notu:** iç kullanım (`pub(crate)`, test yardımcıları) dahil edilmez. Kırıcı bir değişiklik olursa ilgili bölümde not düşülür.

## Yapılacaklar

1. **[Tamamlandı 2026-12-14] Bu repoyu bölmek (önce bu; yalnızca doküman, kod yok):**
   - Fast ajanlarla her `crates/*/architecture.md` dosyası `ARCHITECTURE.md` + `API.md` dosyalarına bölünür (içerik yeniden yazılmaz, taşınır ve yoğunlaştırılır).
   - Büyük alt modüller için `ARCH.md`. Aday modüller: `server/src/fleet/server`, `server/src/telegram`, `server/src/main_agent`, `harness-agent/src/accounts`, `harness-agent/src/tools/subagent`.
   - Kök `architecture.md` workspace genel bakışı ve doküman haritası olarak kalır.
   - `API.md` dosyalarında parametre ve dönüş tipleri ile trait'ler yukarıdaki şarta göre eksiksiz olmalı. Bunu koddan doğrulamak gerekir; tahmin edilmemeli.
   - `AGENTS.md` §1 doküman giriş noktaları güncellenir.
   - Paralel fast ajanlara ayrık crate'ler verilir.
   - **Durum (2026-12-14):** Tüm crate'ler `ARCHITECTURE.md` + `API.md` (ve gereken büyük alt modüllerde `ARCH.md`) olarak bölündü; bilgi bankası (`bootstrap_project_docs`) da yeni ağacı (`ARCHITECTURE.md`, `API.md`, `**/ARCH.md`) tarayacak şekilde güncellendi.
2. **[Tamamlandı 2026-12-14] `mini_harness docs check` (kod):** dosya boyutu, zorunlu başlıklar, `synced_at` varlığı ve bayatlık, sır taraması, kırık iç bağlantılar. Sonuç doğrulama kapılarına eklenebilir.
3. **[Tamamlandı 2026-12-14] Bilgi bankası senkronu:** `bootstrap_project_docs` yeni ağacı tarar (`ARCHITECTURE.md`, `API.md`, `**/ARCH.md`). Uzak worker'daki projeler için `files/list` + `files/read` ile çekilir.
4. **(Kapsam dışı → `todo/fikir/modul-karti-ve-sub-manager-hafizasi.md`, ONAYSIZ BAŞLAMA)** Sub-manager hafızası bu şemanın üstüne kurulur: tazelik protokolü, iş bitince dokümanın güncellenmesi, WriteFence, sıkıştırma promptları.

## Kabul Kriterleri

- Her crate'te `ARCHITECTURE.md` (≤ ~8 KiB) ve `API.md`; gereken büyük modüllerde `ARCH.md`; her dosyada `synced_at`.
- `API.md`'deki imzalar ve tipler kodla birebir uyumlu. Rastgele seçilen 10 imza koddan kontrol edilir.
- Main Agent `knowledge search` ile örneğin "`ToolCallParams` alanları" sorgusuna `harness-core/API.md` sayfasını buluyor.
- `docs check` temiz geçiyor; bayat doküman örneğinde uyarı veriyor.
