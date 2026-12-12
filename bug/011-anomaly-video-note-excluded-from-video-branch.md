# [ANOMALY] `video_note` excluded from `animation | video` branch in `telegram/media.rs`

- **Type:** anomaly
- **Observed issue / reproduction context:**
  In `crates/server/src/telegram/media.rs:676`, the video/animation handling branch checks `if matches!(media.kind, "animation" | "video")`, omitting `"video_note"` (Telegram round video messages, which are extracted by `direct_media_ref` at `media.rs:86-94` and sniffed as `video/mp4` at `media.rs:270-271`). As a result, `video_note` skips the `silent_video_note` / thumbnail fallback path and instead falls through to `attach()` at `media.rs:755`, where `reader_key("video/mp4")` routes it to `media_reader.audio` (`media.rs:439`).
- **Affected files / components:**
  - `crates/server/src/telegram/media.rs:676` (`collect`)
  - `crates/server/src/telegram/media.rs:86-94` (`direct_media_ref`)
- **Acceptance criteria:**
  - `video_note` is handled consistently with `video` (including `animation | video | video_note` or explicit routing) and covered by a unit test.
