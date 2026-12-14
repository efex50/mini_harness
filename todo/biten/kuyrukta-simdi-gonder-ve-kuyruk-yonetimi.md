> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Kuyrukta (Queue) "Şimdi Gönder" Seçeneği ve Kuyruk Yönetimi

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

Tur meşgulken gönderilen mesajlar `ReplCore` kuyruğuna alınıyor ancak `Cancel` kuyruğu tamamen siliyor; kuyruktaki bir mesajı mevcut turu keserek anında gönderme veya tekil silme mekanizması bulunmuyordu.

## Yapılacaklar / Doğrulama

- [x] **`ReplCore` Kuyruk Komutları (`crates/repl-core/src/api.rs` + `core.rs`):** Kararlı kimlikli `QueuedItem { id, text }`, `StatusSnapshot.queued_items`, `Phase::Cancelling { token, preempt }`, `ReplCommand::SubmitNow`, `SendQueuedNow(u64)` ve `DropQueued(u64)` eklendi. Preempt iptali bekleyen onayları reddedip kalan kuyruğu korur, seçili öğeyi öne çeker ve tur sonlandığında hemen başlatır; düz `Cancel` kuyruğu temizlemeye devam eder; dolu kuyrukta `SubmitNow` son öğeyi düşürüp uyarır.
- [x] **Bridge RPC Uçları (`nvim_bridge.rs` + `tab_methods.rs` + `state.rs` + `rpc.lua`):** `repl/submit` (`now: true`), `repl/queue_send_now` ve `repl/queue_drop` uçları ile `status/update` içinde `queued_items` akışı eklendi.
- [x] **Neovim UI Kuyruk Kontrolü (`init.lua` + `prompt.lua`):** Kuyrukta öğe varken prompt winbar'ında `Queue: N (<Space>q)` gösteriliyor; `<Space>q` / `:MhQueue` yüzen kuyruk penceresinde `<CR>`/`s` ile **Şimdi Gönder**, `d`/`x` ile **Sil** yapılabiliyor; prompt içinde `<M-S-CR>` / `<C-S-CR>` doğrudan mevcut turu kesip gönderiyor.
- [x] **Doğrulama:** `cargo test -p repl-core -p client` (`34 + 151` yeşil) ve headless Neovim Lua testleri (`94 tests, 0 failed`) geçti.
