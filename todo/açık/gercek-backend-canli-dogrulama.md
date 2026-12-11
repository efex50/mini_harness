# Gerçek Backend Canlı Doğrulama

- **Durum:** canlı-doğrulama *(otomatik testler yeşil, manuel smoke test bekliyor)*
- **Tarih:** 2026-12-09

## Bağlam

Otomatik testler yeşil durumdadır; gerçek ACP backend süreçleriyle kalan birkaç manuel smoke test senaryosunun canlı ortamda doğrulanması gerekmektedir.

## Yapılacaklar / Doğrulama

- [ ] `native_compact` (`claude-agent-acp`) canlı doğrulaması
- [ ] `session/fork` primer (cache isabet oranı ölçümü)
- [ ] Boşta uzak slot bırakma / lazy acquire (`connect`)

### Tamamlanan Canlı Doğrulama Notları
- Neovim etkileşimli terminal smoke testi `<Space>h`, `session/load`, `/compact`, `/subagent` `--debug-cinema` + PTY ile doğrulandı.
- Süreç başına çoklu oturum `agy acp` ile canlı doğrulandı ve `session_cap = 5` yapıldı.
