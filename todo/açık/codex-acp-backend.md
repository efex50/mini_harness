# Codex ACP Backend'i

- **Durum:** açık
- **Tarih:** 2026-12-13

## Bağlam

Bugünkü backend'ler: `claude` (`claude-agent-acp`), `agy` (`agy acp`), `opencode` — `crates/harness-agent/src/backends/{claude,gemini,opencode}.rs`, `BackendPreset` (`backends/mod.rs`). Kullanıcı isteği (2026-12-13): OpenAI **Codex** ajanı da ACP backend'i olarak eklensin.

Codex'in kendi ACP sunucusu yok; Zed'in köprüsü `codex-acp` (`zed-industries/codex-acp`) kullanılır. Ayrıntılar (paket adı, sürüm, desteklenen ACP yetenekleri: `session/load`, `set_model`, mod/izin, görsel girdi) uygulama öncesi **canlı doğrulanmalı** — aşağıdakiler varsayımdır.

## Yapılacaklar / Doğrulama

- [ ] Araştırma: `codex-acp` kurulum yolu (npm/binary), `initialize` yanıtındaki `agentCapabilities` / `promptCapabilities`, `session/load` desteği, model listesi ve reasoning effort parametresi, izin akışı (`session/request_permission`), MCP sunucusu enjeksiyonu (harness araçları + `subagent`).
- [ ] `BackendPreset::Codex` + `backends/codex.rs` (`claude.rs`/`opencode.rs` kalıbı): komut çözümü (`CODEX_ACP_CMD` env'i, `CLAUDE_ACP_CMD` gibi), varsayılan model, reasoning seviyeleri, `catalog_models_for`.
- [ ] **Hesap izolasyonu (`accounts/`):** hesap başına `CODEX_HOME=<account_home>` (ChatGPT girişi `auth.json` orada); host'taki `OPENAI_API_KEY`, `CODEX_API_KEY` vb. `env_remove`; `bwrap` ile credential dizini maskeleme diğer backend'lerle aynı; login (`codex login`) **yalnızca insan** (`mini_harness account login`).
- [ ] `isolation::check` için ucuz giriş yoklaması (`codex login status` benzeri — doğrula) → hesap sağlık monitörü (`account_health`) ve Telegram logout uyarıları Codex'i de kapsasın.
- [ ] Kota/usage: ChatGPT planı 5 saatlik / haftalık limitlerini okuma yolu araştır (Codex'in rate-limit bilgisi); bulunamazsa in-band hata (`usage limit` mesajı) → `cache_robin` soğuma ve failover.
- [ ] Rol kataloğu: `fast` / `coder` / `designer` için Codex model eşlemesi (`tools/roles.rs`, `role_catalog.rs`); `todo/açık/coder-agy-sonnet-ve-backend-failover-sirasi.md`'deki sıralı aday listesiyle uyumlu.
- [ ] Yüzeyler: CLI `--backend codex`, `subagent(backend="codex")` şeması, Neovim/Web ayar ve envanter ekranları, `remote.rs` / worker `managed.rs` backend listeleri, `mini_harness -h agent`.
- [ ] Testler (mock ACP ile) + canlı smoke: tek prompt, araç çağrısı, `session/load`, subagent, hesap seçimi.
- [ ] Dokümanlar: `crates/harness-agent/architecture.md`, `AGENTS.md` gotchas.
