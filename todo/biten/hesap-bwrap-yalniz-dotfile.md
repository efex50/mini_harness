> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Hesap İzolasyonu: `bwrap` Varsayılan Olarak Yalnız Dotfile Yönlendirmesi (tmpfs Yok)

- **Durum:** uygulandı 2026-12-13 (varsayılan `dotfiles`, `settings.json` `"account_isolation": "strict"` ile eski davranış) — taşınabilir: `todo/biten/`
- **Tarih:** 2026-12-13

## Bağlam

`crates/harness-agent/src/accounts/isolation.rs` `build_plan` bugün hesaplı her ACP/CLI başlatmasını `bwrap` ile sarıyor (`bwrap_base`: `--bind / /`, `--dev-bind /dev`, `--proc /proc`, `--unshare-pid`) ve üstüne:
- `--tmpfs <data>/accounts` (tüm hesap kök dizinini maskeler), sonra yalnız seçili hesabın evini geri `--bind` eder;
- Claude: ek olarak `--tmpfs ~/.claude`;
- Agy: hesap evini `~/.gemini` üzerine `--bind` eder (bwrap yoksa fail-closed);
- Hesapsız başlatmada da hesap varsa `--tmpfs <data>/accounts`.

Kullanıcı isteği (2026-12-13): **"bwrap sadece dotfile ayarlamak için kullanılsın; tmpfs falan standart olarak kullanılmasın."**

## İstenen

- Varsayılan mod `dotfiles`: bwrap yalnızca hesabın dotfile/config dizinini beklenen yere bağlar (ör. agy: `<account_home>` → `~/.gemini`; Codex: `CODEX_HOME` env yeterliyse bwrap hiç gerekmeyebilir; Claude: `CLAUDE_CONFIG_DIR` env yeterli). `--tmpfs` maskeleri (`<data>/accounts`, `~/.claude`) varsayılanda **yok**.
- Eski davranış isteğe bağlı mod olarak kalsın: `settings.json` → `account_isolation = "dotfiles" | "strict"` (varsayılan `dotfiles`); `strict` bugünkü tmpfs maskelerini uygular.
- `env_remove` listeleri (API anahtarları) her iki modda aynen kalır.

## Güvenlik Notu (karar öncesi kullanıcıya sunulacak)

- `AGENTS.md` §3.2 değişmezi: "`<data>/accounts` … `bwrap --tmpfs` ile maskelenir". `dotfiles` varsayılanıyla bu değişmez **ajan sürecinin kendisi için** gevşer: ajanın **yerel** (native) araçları (Codex shell/apply_patch, agy `read_file`, Claude native araçları açıksa) diğer hesapların kimlik dosyalarını okuyabilir. Değişmez metni buna göre güncellenmeli.
- Etkilenmeyen katman: mini_harness'ın kendi `shell` aracı sandbox'ı (`harness_core::tools::shell` bwrap) ve `WorkspaceGuard::check_scope` hard-deny'ı ayrı; `<data>/accounts` orada yasaklı kalmalı.
- Codex entegrasyonu planındaki (`docs/archive/research/codex-chatgpt-entegrasyon-plani.md` §3) "minimal mount namespace + tmpfs" önerisi bu kararla çelişir → `dotfiles` varsayılanına göre güncellenecek (`strict` modda uygulanır).

## Yapılacaklar

- [ ] `AccountIsolationMode { Dotfiles, Strict }` + ayar okuma; `build_plan` iki dala ayrılır.
- [ ] Claude/Codex `dotfiles` modunda yalnız env (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`) ile, bwrap'sız çalışabiliyor mu doğrula; agy için tek `--bind <home> ~/.gemini`.
- [ ] Testler: iki mod için argv beklentileri (`accounts/tests.rs`), agy fail-closed kuralı (bwrap yoksa) korunur.
- [ ] `AGENTS.md` §3.2 ve `crates/harness-agent/architecture.md` güncellemesi.
