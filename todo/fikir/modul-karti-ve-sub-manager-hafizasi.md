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
