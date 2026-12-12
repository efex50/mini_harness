# Modül Kartı + Sub-Manager Hafızası (Proje İçi Kalıcı Mimari Bellek) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — tasarım aşaması (`ONAYSIZ BAŞLAMA`: tasarım onaylandı, **kodlama onaysız başlamaz**)
- **Tarih:** 2026-12-12
- **Tasarım dokümanı:** `docs/research/modul-karti-sub-manager-tasarimi.md` (neon)

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı fikri ve tasarım çalışmasını onayladı; uygulama (kod, şema, bağımlılık) için ayrıca açık onay gerekir.

## Bağlam

Bugün Middle Manager (proje yöneticisi) hafızası kalıcı ACP oturumunda yaşıyor; resume'da `RESUME_COMPACT_COMMAND` ile sıkıştırılıyor (`crates/worker/src/fleet/worker/fleet_task.rs`). Sorunlar: sıkıştırma kayıplı ve görünmez; kod başka yerden değişince hafıza bayatlar; oturum backend/hesap değişiminde taşınamaz; çok sayıda kalıcı oturum pahalı.

Kullanıcı önerisi: project manager altında her crate / kütüphane-API için **sub-manager**; değişiklik istekleri ilgili sub-manager'a gider, tutarlılık korunur; PM karar verirken sub-manager'larla tartışır veya fast ajanla mimariyi kompakt okur.

## Karar (kullanıcı, 2026-12-12)

- **Asıl hafıza dosya tabanlı olacak** (repo içinde, git ile izlenen "modül kartları") — oturum yalnızca önbellek.
- **Bilgi bankası (SQLite wiki)**, Main Agent'ın bu modüllere erişebilmesi için indeks/ayna olarak kullanılacak.

## Taslak

- **Modül kartı** (ör. `crates/<crate>/architecture.md` veya `.mini_harness/modules/<id>.md`): genel API, değişmezler, kararlar (+gerekçe), tuzaklar, bağımlılıklar, açık işler, `synced_at: <git sha>`.
- **Sub-manager**: talep üzerine açılır; karta + `git diff <synced_at>..HEAD -- <modül yolu>`'na bakarak tazelenir; yazma scope'u kendi modül diziniyle sınırlı; iş bitince kartı ve `synced_at`'i geri yazar.
- **PM**: önce fast ajanla ilgili kartların kompakt özeti; derin soru → sub-manager `advise`; çapraz-modül değişiklikte önce API sözleşmesi, sonra paralel uygulama.
- **Compact prompt**: yapılandırılmış (API / değişmez / açık iş korunur); kart kaynak olduğu için compact riski düşer.
- **Main Agent erişimi**: kartlar bilgi bankasına senkronlanır (sayfa başına modül), Main Agent `knowledge` araçlarıyla arar.
- Eşik: küçük projelerde kapalı; modül sayısı/boyut eşiği veya elle açma.


## Revizyon 1 (kullanıcı, 2026-12-12): Ayrı kart dizini yerine kodun yanında genel amaçlı dokümanlar

`.mini_harness/modules/<id>.md` kartları **yerine** repo içinde, kodun yanında duran standart dokümanlar kullanılacak (isimler kesinleşmedi):

- Crate kökünde `ARCHITECTURE.md` (genel bakış, değişmezler, kararlar; ≤ ~8 KiB) + `API.md` (dışa açık API/sözleşme özeti).
- Büyük ve dallanan alt modüllerde modül klasörüne `ARCH.md` (isteğe bağlı; yalnızca gerektiğinde).
- **Sahiplik konumdan türer:** bir doküman bulunduğu klasörü ve alt klasörlerini kapsar (kendi `ARCH.md` dosyası olan alt klasör hariç). `paths` front-matter gereksiz; bu ağaç aynı zamanda sub-manager hiyerarşisi ve WriteFence sınırıdır.
- `/docs` altı yerine **kodun yanında**: aynı commit'te kod ve doküman birlikte değişir, dosya taşınınca kopmaz.
- Tazelik: küçük başlık satırı `<!-- synced_at: <sha> -->`; `git diff` / bayatlık / write-back protokolü (§2) aynen geçerli.
- İndeks elle tutulmaz; doküman ağacından otomatik çıkarılır. KB slug = dosya yolu (bootstrap zaten `architecture.md` tarıyor, genişletilir).
- **Koruma değişikliği:** dokümanlar coder tarafından da düzenlenebilir (yetki vermez, her zaman untrusted data; risk kod değişikliğiyle aynı, git incelemesinde görünür). `module_card` yazma aracı + ro-bind yerine doğrulama komutu: `mini_harness docs check` (boyut, zorunlu başlıklar, sır taraması, bayatlık); doğrulama kapılarına eklenebilir.
- Bu repo için geçiş: büyük `crates/*/architecture.md` dosyaları `ARCHITECTURE.md` + `API.md` + alt modül `ARCH.md` dosyalarına **bölünür** (yeniden yazılmaz). Aday alt modüller: `server/fleet/server`, `server/telegram`, `server/main_agent`, `harness-agent/accounts`, `harness-agent/tools/subagent`.
