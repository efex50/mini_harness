> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# `agy` Oturum İzolasyonu, Yaşam Döngüsü ve Otomatik Temizlik (GC)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

`agy acp` her `session/new` çağrısında (ephemeral `advise`, `subagent`, Telegram `media`, `compact`, `design_loop` dahil) hesap dizinleri (`<data>/accounts/<name>/antigravity-cli/brain`) altına yeni bir konuşma kaydediyor.

## Uygulanan Mimari

- **Adım 0 Bulgusu:** `agy acp --app-data-dir mini-harness-eph` auth'u `antigravity-cli` içinde aradığı için `Authentication required` döndürdü. Bu yüzden izole yönetilen hesap dizinleri (`bwrap --bind <data>/accounts/<name> ~/.gemini`) + **ledger-only GC** mimarisi uygulandı; kişisel `~/.gemini/antigravity-cli` dizinine asla dokunulmaz ve GC tarafından sabit olarak reddedilir (`ensure_not_personal_gemini`).
- **Sınıflandırma ve TTL (`crates/harness-agent/src/agy_store/`):**
  - `Ephemeral` (`advise`, `subagent`, `media`, `compact`, `design_loop`): 24 saat / max 200 adet (hatalılar post-mortem için 7 gün).
  - `Oneshot`: 7 gün.
  - `Ui`: 30 gün.
  - `Main` / `Manager`: TTL yok, pinlenebilir ve canlı oturumlar GC tarafından korunur.
- **Güvenli Ledger + GC:** `<data>/agy_sessions/ledger.jsonl` (`0600`, yalnızca id/etiket/zaman — sır/prompt yok), `O_EXCL` `gc.lock`, atomik `.mh-trash` → `remove_dir_all`.
- **Sunucu Arka Plan GC (`crates/server/src/fleet/server/admin.rs`):** 30 dakikada bir çalışan arka plan görevi + canlı oturum koruması + yalnızca metadata içeren `agy.gc` audit olayı.
- **CLI (`src/sessions_cli.rs`):** `mini_harness sessions list|show|export|pin|unpin|prune [--dry-run] [--yes] [--legacy --account <name>]`.

## Yapılacaklar / Doğrulama

- [x] **Adım 0:** `agy acp --app-data-dir mini-harness-eph` doğrulandı (`Authentication required` bulgusuyla ledger-only + managed account dir tasarımına geçildi).
- [x] **Adım 1–3 (`crates/harness-agent`):** `SessionPurpose`, `agy_store/{mod,ledger,gc}.rs` ve `AcpSession::open_on` ledger kaydı eklendi (`17/17` test).
- [x] **Adım 4–6 (`crates/server`):** Sunucuda 30 dakikalık arka plan GC görevi, canlı `MainAgent`/`Manager` oturum koruması ve `agy.gc` metadata-only audit eklendi.
- [x] **Adım 7–8 (`src/sessions_cli.rs`):** `mini_harness sessions list|show|export|pin|unpin|prune` (normal + `--legacy --account <name>`) eklendi.
- [x] **Doğrulama:** `cargo fmt --check`, `cargo check --workspace --all-targets`, `worker --no-default-features`, `worker-lite`, `cargo clippy --workspace --lib --bins -- -D clippy::unwrap_used`, `cargo test` tamamı geçti.
