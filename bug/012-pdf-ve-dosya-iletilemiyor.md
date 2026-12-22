# PDF ve diğer dosyalar iletilemiyor

## Bildirilen sorun

Kullanıcı, `mini_harness` üzerinden PDF veya başka bir dosya iletemediğini bildirdi. İletimin yönü, kullanılan arayüz ve varsa hata mesajı henüz bilinmiyor.

## Yeniden üretme

1. Kullanıcının denediği arayüzde ve iletim yönünde küçük, geçerli bir PDF iletmeyi dene.
2. Aynı işlemi arayüzün desteklediği başka bir dosya türüyle tekrarla.
3. Dosyanın hedefe ulaşıp ulaşmadığını ve arayüzün gösterdiği hata mesajını kaydet.

## İncelenecek bileşenler

- İlgili istemcinin dosya eki akışı ve sunucunun eki hedefe taşıyan kodu.
- Bildirim Telegram'a aitse `crates/server/src/telegram/media.rs`, `dispatch.rs` ve `client.rs`.

## Kabul ölçütleri

- Geçerli bir PDF ve desteklenen en az bir başka dosya türü, bildirilen akışta hedefe kullanılabilir biçimde ulaşır.
- İletim başarısızsa arayüz, nedeni belirten bir hata gösterir.
