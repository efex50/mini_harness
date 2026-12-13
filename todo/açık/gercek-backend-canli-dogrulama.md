# Gerçek Backend Canlı Doğrulama

- **Durum:** canlı-doğrulama *(otomatik testler yeşil, manuel smoke test bekliyor)*
- **Tarih:** 2026-12-09

## Bağlam

Otomatik testler yeşil durumdadır; gerçek ACP backend süreçleriyle kalan birkaç manuel smoke test senaryosunun canlı ortamda doğrulanması gerekmektedir.

## Yapılacaklar / Doğrulama

- [ ] `native_compact` (`claude-agent-acp`) canlı doğrulaması
- [ ] `session/fork` primer (cache isabet oranı ölçümü)
- [ ] Boşta uzak slot bırakma / lazy acquire (`connect`)
- [ ] Gerçek `agy` oturumunda Sonnet canlı katalog ID eşleşmesi ve in-band kota geçişi (otomatik testler yeşil; `todo/biten/coder-agy-sonnet-ve-backend-failover-sirasi.md`)
- [ ] Farklı `agy` hesap ev dizinindeki oturum kimliğiyle `session/load` hatasının JSONL history replay yedeğine düşmesi (mock RPC testi yeşil; eski `bug/006`)

### Tamamlanan Canlı Doğrulama Notları
- Neovim etkileşimli terminal smoke testi `<Space>h`, `session/load`, `/compact`, `/subagent` `--debug-cinema` + PTY ile doğrulandı.
- Süreç başına çoklu oturum `agy acp` ile canlı doğrulandı ve `session_cap = 5` yapıldı.
