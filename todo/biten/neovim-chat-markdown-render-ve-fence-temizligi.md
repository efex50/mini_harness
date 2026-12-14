> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Neovim Chat: Markdown Görsel Temizliği (`**`, `---`, `#`, `` ` ``) ve Çift Fence Giderme

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

Neovim sohbet tamponunda (`crates/client/nvim/chat.lua`, `mh_chat`) `**bold**`, `*italic*`, `---` ayraçları, `### ` başlıkları, `` `kod` `` tırnakları ham görünüyordu; ayrıca hem `repl-core/src/reducer.rs` (`fence_wrap`) hem `chat.lua` (`M.heal`) tool çıktısını backtick çitiyle sardığı için çift/üçlü fence (` ```` ` / ` ````` `) gürültüsü oluşuyordu.

## Yapılacaklar / Doğrulama

- [x] **Markdown Extmark Conceal & Stil Katmanı (`crates/client/nvim/chat.lua`):** Ayrı `mh_chat_md` namespace'i ile kod çitleri dışındaki `**bold**`, `*italic*`, `` `kod` ``, `### ` başlıkları, `---`/`***`/`___` yatay ayraçları (temiz `────` kuralı) ve açılış/kapanış fence satırları gizlenip stillendirildi (`MhMdBold`, `MhMdItalic`, `MhMdHeading`, `MhMdInlineCode`, `MhMdRule`, `MhMdFence`); `file_link.lua` extmark'ları ve `markdownHighlight_<lang>` renklendirmesi korundu.
- [x] **Çift Tool Fence Sarmalamasını Kaldırma (`helpers.rs` + `tab_methods.rs` + `init.lua` + `chat.lua`):** `wire_op` ve `view_resync` tool bloklarını `prefenced = true` ile işaretliyor; `chat.finish` ve `chat.set_text` bu blokları ikinci kez ` ```` ` ile sarmıyor, tool çit satırlarını `mh_chat_md` ile görsel olarak gizliyor.
- [x] **Doğrulama:** Headless Neovim Lua testleri (`94 tests, 0 failed`), `cargo test -p repl-core -p client -p harness-agent` (`34 + 151 + 347` yeşil) ve `cargo fmt --check` geçti.
