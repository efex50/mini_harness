> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# UI Ajanı Ara İlerleme Geri Dönüşü ve Canlı Durum Akışı

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

Strict modda (`allow_agent_tools = false`) `agy acp` yerleşik `update_steps` aracını kaybettiği için çok adımlı işlerde ara geri dönüş yazmadan sessiz çalışıyordu; ayrıca ACP `ToolCall`/`Plan` durumları Neovim alt aktivite göstergesine yansıtılmıyordu.

## Yapılacaklar / Doğrulama

- [x] **Etkileşimli Oturum Ara Bildirim Direktifi (`crates/harness-agent/src/acp/mod.rs`):** `AcpSession.interactive` ve saf `progress_directive(interactive, allow_agent_tools, now_plan, is_fork)` kapısı eklendi; yalnızca etkileşimli strict yürütme oturumlarının ilk turuna sabit, önbellek dostu `INTERACTIVE_PROGRESS_DIRECTIVE` ekleniyor (oneshot, advise, subagent, fork base ve plan modu etkilenmiyor).
- [x] **Canlı Aktivite & Plan Gösterimi (`tab_session.rs` + `init.lua` + `store.lua`):** ACP `ToolCall`/`ToolUpdate`/`HarnessToolExecuted` ve `Plan` olayları 100ms throttle ve değişiklik kontrolüyle `activity/update` bildirimi olarak Neovim'e aktarılıyor; `store.lua` no-op değişikliklerde redraw yapmadan `chat.set_activity` içinde aktif araç adını ve plan adım özetini (`plan: 1/3 ...`) canlı gösteriyor.
- [x] **Doğrulama:** `cargo test -p harness-agent -p client` (`347 + 151` yeşil) ve headless Neovim Lua testleri (`94 tests, 0 failed`) geçti.
