> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Otomatik Bug Report → Bug-Fix → Self-Update Döngüsü (`bug_report` + `/bugs`)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

`MainAgent` ve proje Middle Manager'larının harness içinde yakaladıkları bug'ları veya kısıtlamaları yapısal olarak raporlayabilmesi ve isteğe bağlı otomatik fix → test → `update_request(mode="source")` → restart sonrası bildirim döngüsüyle harness'ın kendini iyileştirmesi.

## Yapılacaklar / Doğrulama

- [x] **Kayıt & Araç:** `bug_report` aracı (`report`/`list`/`show`/`close`, `kind: "bug" | "limitation"`, `component`, `repro`, `error_excerpt`), `redact_secrets` + `fingerprint` dedup + rate limit ile SQLite `BugStore` (`crates/server/src/bugs/{mod,store,github,policy}.rs`), GitHub issue senkronu ve Telegram `/bugs` komutu (`crates/server/src/telegram/bugs_cmd.rs`).
- [x] **Middle Manager Fix Handoff Döngüsü & Emniyet Kemerleri:** `MainAgentHub::launch_bug_fix_handoff` ve `watch_bug_fix_handoff` (`crates/server/src/main_agent/workflow.rs`) ile `/bugs fix` ve opt-in `bugs.auto_fix` tetikleyicisi `mini-harness` Middle Manager'ına `direct` fix handoff'u başlatır, `fix_handoff_id` değerini `BugStore` ve `AutoFixCoordinator` üzerinde kalıcı olarak bağlar, `Handoff.last_report_changed_files` üzerinden `verify_diff_paths` ile korunan güvenlik yollarını denetler (ihlalde `needs_human` + Telegram uyarısı), tek-uçuş kilidi + en fazla 2 deneme + cooldown uygular ve `update_request` insan onayını asla atlamaz.
- **Doğrulama:** `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo test --offline -p server` (bugs, workflow, main_agent, telegram) ile doğrulandı.
