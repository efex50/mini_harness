# Kişisel Manager: Hafıza ve Dosya Düzeni

- **Tarih:** 2026-12-22
- **Kaynak:** kullanıcının "Local AI Custom Harness — Mimari ve Hafıza Spesifikasyonu" taslağı, mini_harness'a uyarlandı.
- **Kapsam:** yalnızca `confined` kişisel projeler (`mini_harness/users/<telegram_id>/`).

## Düzen (`<user>` = ajanın çalışma dizini)

```text
<user>/
├── memory/            # düz Markdown hafıza
│   ├── INDEX.md       # tek satırlık harita
│   ├── core/{profile,rules}.md
│   ├── projects/  topics/  refs/  logs/
├── artifacts/<yıl>/   # kullanıcının gönderdiği ve ajanın ürettiği dosyalar
└── skills/<ad>/SKILL.md
```

Embedding, vektör veritabanı ve `[[wikilink]]` yok. Arama `INDEX.md`, göreceli linkler ve `rg` ile yapılır.

## Taslaktan farklar

| Taslak | Uygulanan | Neden |
|---|---|---|
| `/var/lib/harness/users/<id>` → `/workspace` | `/home/efe/mini_harness/users/<id>`, göreceli yollar | Mevcut proje/worker altyapısı |
| Ağ yok | Ağ açık | Kullanıcı kararı: yalnızca dosya erişimi sınırlı |
| Kullanıcı başına Unix soketi / broker | Mevcut worker MCP proxy'si ve opak `OriginRef` | Kimliği sunucu türetir, ajan taklit edemez |
| `memory/` içinde git deposu | Git verisi kullanıcı klasörünün **dışında**, host tarafında | Ajanın yazabildiği `.git/config` ve hook'lar host'ta kod çalıştırabilir |
| `locked: true` yazmayı engeller | Tur sonunda son commit'ten geri yüklenir | Shell yazmaları araç düzeyinde güvenilir engellenemez |
| cgroup sınırları, WordCraft/OfficeCLI/Pandoc, Google Docs köprüsü | Alınmadı | Kullanıcı kararı: yalnızca hafıza yapısı ve artifact düzeni |

## Harness sorumlulukları (worker)

1. İlk kullanımda iskeleti oluşturur, var olan dosyayı ezmez.
2. Tur öncesi snapshot alır (dışarıdan yapılan elle düzenlemeler kaybolmasın).
3. Yeni oturumda `memory/core/*.md` ve `INDEX.md` içeriğini boyut sınırlı `<data>` bloğu olarak bağlama ekler.
4. Tur sonunda (hata ve iptal dahil) kilitli dosyaları geri yükler, sonra değişiklik varsa commit alır.
5. Sembolik link izlenmez. Hafıza işlemi başarısız olursa tur iptal edilmez, loglanır.
