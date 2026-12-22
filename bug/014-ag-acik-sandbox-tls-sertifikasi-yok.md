# 014 — İnterneti açık normal projelerde HTTPS sertifika hatası veriyor

- **Tarih:** 2026-12-22
- **Önem:** orta
- **Bileşen:** `crates/harness-core/src/tools/shell.rs` (`system_bind_args`)

## Belirti

Fedora'da `/etc/ssl/certs`, `/etc/pki` altına sembolik linktir ve `/etc/pki` sandbox'a bağlanmaz. Ağ politikası `on` olan normal projede `curl https://…` 77, Python `CERTIFICATE_VERIFY_FAILED` verir. Gerçek bwrap + pasta ile denenerek doğrulandı.

## Durum

Kişisel (`confined`) klasörlerde çalışıyor. DNS sorunu (`127.0.0.53` sandbox ağında yok) her iki türde de düzeltildi.

## Olası çözüm

`CONFINED_ETC_PATHS` içindeki TLS yollarını bütün sandbox'lara bağla.

## Doğrulama

Ağı açık normal projede `curl https://example.com` 200 dönmeli.
