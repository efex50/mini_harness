# Ortak Mesajlaşma Altyapısı: Telegram, Discord, WebUI Tek Katmanda — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-22

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam

Sunucunun Telegram köprüsü ile host `tg-send` CLI'ı aynı bot token'ını kullanır ama ayrı kodlardır. Bugünkü bağları:

- `tg_send` MCP aracı `tg-send` ikilisini çalıştırır; yalnızca **gönderir**, `getUpdates` çağırmaz.
- `tg_contacts` aynı rehberi okur ve kişi ekler.
- `tg-send recv --unregistered`, sunucunun yazdığı `unregistered.json` dosyasını okur.

Ortak olmayan kısım gelen mesajlardır. Telegram bot başına tek güncelleme kuyruğu tutar: sunucu long polling ile alıp onayladığı güncellemeyi `tg-send recv` / `users discover` artık göremez, aynı anda çekilirse 409 oluşur.

## Fikir

1. **Tek alıcı:** Güncellemeleri yalnızca sunucu çeker ve sınırlı, redakte edilmiş ortak bir gelen kutusuna (SQLite) yazar. Her tüketici kendi okuma imlecini tutar; birinin okuması diğerinden mesaj eksiltmez.
2. **`tg-send` ince istemci olur:** Sunucu çalışıyorsa gönderme, alma ve rehber onun üzerinden gider. Sunucu kapalıysa doğrudan Telegram'a gönderebilir; doğrudan alma güncellemeleri onaylamaz.
3. **Tek rehber:** Kişi, rol ve kanal adresleri tek yerde. "Mesaj gönderilebilir" ile "bota erişebilir" ayrı yetkiler olarak kalır.
4. **Kanal bağımsız alt katman:** Ortak mesaj, dosya, kişi ve onay kartı tipleri; altında Telegram, Discord ve WebUI adaptörleri. Kanala özgü yetenekler (düğme, mesaj düzenleme, dosya sınırı) adaptörün bildirdiği özelliklerdir.

## Karara Bağlanacaklar

- Hangi mesajlar, ne kadar süre saklanacak? Kayıtlı kullanıcıların özel mesajları bugün ortak bir kutuya yazılmıyor.
- `tg-send` sunucuya hangi yerel yol ve yetkiyle bağlanacak?
- Mevcut `crates/server/src/telegram/*` kademeli olarak nasıl adaptöre dönüşecek?

## Korunacak Değişmezler

- `AGENTS.md` §3.4 Telegram izolasyonu her kanalda geçerli olur: yetkisiz kişi Main Agent'a ulaşmaz, model hedef sohbeti `OriginRef` dışında seçemez, onayı yalnızca yetkili insan verir.
- Yabancı metni güvenilmeyen veridir; sırlar ve token mesajları gelen kutusuna yazılmaz.

## Olası İlk Dilimler (onaydan sonra)

- [ ] Ortak gelen kutusu ve tüketici imleçleri; `tg-send recv` sunucudan okur
- [ ] Rehberin tek kaynağa taşınması
- [ ] Kanal arayüzü; Telegram'ın davranış değişmeden ilk adaptör olması
- [ ] İkinci adaptör (Discord veya WebUI) ile arayüzün sınanması

İlgili: [canli-ses.md](canli-ses.md) (Discord ses odası).
