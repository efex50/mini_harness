# Todo Organizasyon Rehberi (`todo/`)

Bu dizin, `mini_harness` projesindeki tüm aktif işleri, tamamlanan kayıtları ve gelecek fikirlerini tek bir monolitik dosya yerine modüler `.md` dosyaları hâlinde takip etmek için kullanılır.

---

## Dizin Yapısı

- **`todo/açık/`** — Aktif / sıradaki işler ve canlı doğrulama bekleyen maddeler.
- **`todo/biten/`** — Tamamlanmış işler (tamamlanma tarihi ve kısa doğrulama özetiyle).
- **`todo/fikir/`** — Kullanıcı açıkça onay vermeden **kesinlikle başlanmayacak** mimari fikirler ve gelecek önerileri. Her dosya `ONAYSIZ BAŞLAMA` etiketi taşır.

---

## Dosya Adlandırma ve Standart Şablon

- **Dosya adı:** Küçük harf, ASCII kebab-case olmalıdır (örn. `kisa-konu-adi.md`; Türkçe karakter `ç, ğ, ı, ö, ş, ü` veya boşluk kullanılmaz).
- **Standart Markdown şablonu:**

```markdown
# <Başlık>

- **Durum:** <açık | canlı-doğrulama | tamamlandı | fikir — ONAYSIZ BAŞLAMA>
- **Tarih:** YYYY-MM-DD

## Bağlam

<Sorunun, ihtiyacın veya mimari motivasyonun kısa ve net özeti.>

## Yapılacaklar / Doğrulama

- [ ] <Adım veya doğrulama maddesi>
```

---

## Yaşam Döngüsü Kuralı

1. **Yeni iş** açılırken → `todo/açık/<kisa-konu-adi>.md` olarak oluşturulur (`Durum: açık` veya `canlı-doğrulama`).
2. **Mimari fikir / gelecek önerisi** kaydedilirken → `todo/fikir/<kisa-konu-adi>.md` olarak oluşturulur ve başlık/durum/uyarı bloklarında `ONAYSIZ BAŞLAMA` açıkça belirtilir. Kullanıcı açıkça istemeden tasarım, kodlama veya bağımlılık ekleme yapılmaz.
3. **Tamamlanan iş** doğrulandıktan sonra → dosya `todo/biten/` altına taşınır, `Durum: tamamlandı`, güncel tarih ve kısa doğrulama özeti eklenir; ardından kök [`TODO.md`](../TODO.md) indeksi güncellenir.
