# Known Bugs

> Son güncelleme: 2026-12-09. Bilinen açık hata yok.

## Çözülen Son Hatalar (2026-12-09)
- **[Çözüldü] Headless / Main Agent oturumunda `mini-harness-admin` MCP araçları `user denied permission` / `(empty response)`:**
  - `crates/harness-core/src/mcp_ident.rs`, `crates/harness-agent/src/acp/types.rs` ve `crates/server/src/admin/tools.rs` içine strict `mcp(<server>/<tool>)` ayrıştırıcısı eklendi (negatif spoofing testleriyle).
  - `reject_permission_response` artık otomatik olarak `reject_always` yerine `reject_once` seçiyor (oturum zehirlenmesi engellendi).
  - `crates/server/src/admin/agent/tools.rs` araç hatalarını `isError: true` olarak ajana döndürüyor; `crates/server/src/telegram/dispatch.rs` `"blocked"` olaylarını yakalayıp `(empty response)` yerine açıklama basıyor.
- **[Çözüldü] Telegram `.mp4` GIF → `audio/mp4` → `voice.m4a` halüsinasyonu:**
  - `crates/server/src/telegram/types.rs` ve `media.rs` içine `animation`/`video` önceliği, sınırlı ISO-BMFF (`hdlr` `vide`/`soun`) ayrıştırıcısı, thumbnail + metin notu yolu ve `[NO_SPEECH]` / `[UNINTELLIGIBLE]` anti-halüsinasyon sertleştirmesi eklendi.
