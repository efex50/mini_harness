> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Neovim Chat İçi Tıklanabilir Dosya Linkleri & Salt-Okunur Sekme Görüntüleme

- **Durum:** tamamlandı
- **Tarih:** 2026-12-10

## Bağlam

Ajan yanıtlarında `[roles.rs](file:///home/efe/projeler/mini_harness/crates/harness-agent/src/tools/roles.rs#L16-L49)` biçiminde markdown dosya/satır linkleri yer alıyor. Neovim UI (`chat.lua`) içinde bu linklerin doğrudan açılabilmesi, kullanıcıya kodu anında inceleme kolaylığı sağlayacak.

## Yapılacaklar / Doğrulama

- [x] **Markdown `file://` Link Ayrıştırma (`file_link.lua` + `chat.lua`):** `[etiket](file:///mutlak/yol#L16-L49)` (tek satır `#L16`, satır aralığı `#L16-L49`, satırsız `file:///...` ve `%20` çözümleme) kalıpları tespit edilip extmark highlight/conceal ile temiz gösteriliyor.
- [x] **Yeni Sekmede Salt-Okunur Açma (`<CR>` / `gf` / tık):** Link üstünde `<CR>`, `gf` veya tıklandığında dosya yeni bir Neovim tabpage'inde **salt-okunur (`modifiable = false`, `readonly = true`)** olarak açılıyor, imleç hedef satıra odaklanıyor ve varsa aralık geçici vurgulanıyor.
- [x] **İzinle Düzenleme Moduna Geçiş:** Salt-okunur dosya sekmesinde `e` / `:MhEditFile` açık onay diyaloğu ile düzenleme moduna (`modifiable = true`, `readonly = false`) geçiyor; workspace dışı dosyalarda ek uyarı gösteriliyor.
- [x] **Güvenlik & Kenar Durumları:** Symlink çözümleme sonrası `<data>/accounts` ve hassas dizin/dosyalar (`.ssh`, `.gnupg`, `.aws`, `.credentials.json`, `admin.token`, `ctl.token`, `serve.toml`, `.env`) reddediliyor; eksik dosya / dizin / geçersiz satır numarası `safe.*` ile hatasız bildiriliyor. `file_link.lua` `nvim_launcher.rs` runtime manifestine gömüldü; headless Lua testleri (`90 tests, 0 failed`) ve `cargo test --offline -p client` (148/148) yeşil.
