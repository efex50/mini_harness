# [ANOMALY] `video/webm` missing from Telegram media magic-byte `sniff()`

- **Type:** anomaly
- **Observed issue / reproduction context:**
  In `crates/server/src/telegram/media.rs`, `sniff()` only recognizes PNG, JPEG, GIF, WEBP, PDF, OGG, WAV, FLAC, MP3, and ISO-BMFF (`ftyp` / MP4). WebM (`video/webm`, EBML header `0x1A 0x45 0xDF 0xA3`) is not recognized. When a `.webm` video or animation is sent via Telegram, `sniff()` returns `None`, so it falls back to `application/octet-stream` (`media.rs:680, 736`) and is never routed as `video/*` to native ACP blocks or media readers.
- **Affected files / components:**
  - `crates/server/src/telegram/media.rs:247-278` (`sniff`)
  - `crates/server/src/telegram/media.rs:676-681, 736` (callers)
- **Acceptance criteria:**
  - `sniff()` detects EBML/WebM (`1A 45 DF A3`) and returns `Some("video/webm")`.
  - Unit test in `crates/server/src/telegram/media.rs` verifies `.webm` magic-byte sniffing.
