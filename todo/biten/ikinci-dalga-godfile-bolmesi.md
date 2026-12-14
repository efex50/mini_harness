> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# 2. Dalga Godfile Bölmesi (Opsiyonel)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

1. dalga (5 dev dosya: `server.rs`, `nvim_bridge.rs`, `worker.rs`, `api.rs`, `repl.rs`; ~40.4K satır → 3.9K kök) tamamlandıktan sonra kalan 2.000–3.500 satırlık aday dosyaların modülerleştirilmesi.

## Yapılacaklar / Doğrulama

- [x] `crates/workflow-core/src/design_loop.rs` (3.547 satır)
- [x] `crates/harness-agent/src/tools/subagent.rs` (3.470 satır)
- [x] `crates/server/src/admin/agent.rs` (2.975 satır)
- [x] `crates/server/src/fleet/tokens.rs` (2.847 satır)
- [x] `crates/harness-agent/src/tools/subagent_broker.rs` (2.660 satır)
- [x] `crates/harness-agent/src/fleet/ctl.rs` (2.565 satır)
- **Doğrulama:** `cargo fmt/check` ve workspace testleri ile doğrulandı.
