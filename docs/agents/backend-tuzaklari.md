# Backend & Sandbox Tuzakları

> Ana kurallar: [`AGENTS.md`](../../AGENTS.md) §4 · Orkestrasyon: [orkestrasyon.md](orkestrasyon.md) · Hesap aileleri: [`crates/harness-agent/src/accounts/ARCH.md`](../../crates/harness-agent/src/accounts/ARCH.md)

- **`CLAUDE_ACP_CMD`:** Birden fazla `mini_harness --backend claude` paralel başlatıldığında `npx @agentclientprotocol/claude-agent-acp` `spawn ETXTBSY` yarışına girebilir. Kurulu önbellek ikilisini `CLAUDE_ACP_CMD` env'i ile vererek anında başlat.
- **`codex` backend & `chatgpt` hesapları:** ACP adaptörü `codex-acp`'dir; çözüm sırası `CODEX_ACP_CMD` → `PATH` → `~/.local/bin/codex-acp` (yoksa `npm i -g @agentclientprotocol/codex-acp`). Her ChatGPT hesabı `CODEX_HOME=<account home>/codex` ile ayrıştırılır. `codex login status` kararını **stderr**'e yazar (check birleşik çıktıyı okur). Kota, `codex` app-server üzerinden `initialize` + `account/rateLimits/read` ile alınır (5h/7d; `account/read` ağ maliyeti için atlanır); cihaz girişi (`codex login --device-auth`) yerel etkileşimli terminal ister.
- **`bwrap` Sandbox & `$HOME`:** `mini_harness` shell sandbox'ı `--allow-outside-workspace` yoksa `$HOME`'u çalışma dizinine yönlendirir, host `~/.cargo` ve `~/.rustup` dizinlerini salt-okunur bağlayıp `CARGO_HOME`/`RUSTUP_HOME` ortam değişkenlerini bunlara ayarlar, ayrıca `XDG_{CACHE,CONFIG,DATA,STATE}_HOME`'u `/tmp` tmpfs'ine yönlendirir (depo kökünde dotfile çöpü oluşmaz). Çevrimdışı `cargo` komutları sandbox içinde çalışır; ağ gerektiren işlemler host shell'den çalıştırılır.
- **`agy acp` Davranışı:**
  - `session_cap = 5` çoklu oturum ve native `session/load` destekli.
  - `promptCapabilities.audio = false`: inline ACP `type="audio"` bloklarını yoksayar; Telegram sesli mesajları (`audio/ogg`) için `crates/server/src/telegram/media.rs` izole `0700` geçici dizinde `allow_agent_tools = true` + `plan_mode = true` ile `agy`'nin yerel `read_file` aracını kullanır.
  - Argümansız `agy` login sonrası etkileşimli REPL'e düşer (`src/account_cli.rs` `check()` yoklayarak giriş tamamlandığı an REPL'i kapatır).
- **`claude` & `opencode` Usage:**
  - `claude auth status` ~62 ms sürer, sıfır LLM token tüketir; 401/403 durumunda token tazelemek ve 4 saatlik arka plan idle refresh için kullanılır.
  - Claude canlı kota: `<account_home>/.credentials.json` (`claudeAiOauth.accessToken`) → `GET https://api.anthropic.com/api/oauth/usage` (`anthropic-beta: oauth-2025-04-20`).
  - OpenCode DeepSeek bakiye: `~/.local/share/opencode/auth.json` (`deepseek.key`) → `GET https://api.deepseek.com/user/balance`.
  - Host dosya/ağ okuyan yardımcılar (örn. `fetch_opencode_deepseek_usage`) `if cfg!(test) { return None; }` ile birim testlerden izole edilmelidir.
