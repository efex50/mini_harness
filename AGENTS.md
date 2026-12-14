# AGENTS.md — `mini_harness` Proje Yönetimi & Mühendislik Rehberi

Bu dosya, `mini_harness` deposunda çalışan tüm AI ajanları (Lead Orchestrator, Middle Manager, Coder, Reviewer) için tek doğruluk kaynağıdır. Kod tabanında değişiklik yapmadan önce bu kuralları ve değişmezleri izle.

---

## 1. Proje Haritası & Dokümantasyon Giriş Noktaları

Mimariyi tahmin etmek yerine önce ilgili dokümanları oku:
- **Kök Mimari:** `architecture.md`
- **Crate Mimarileri:** `crates/<crate>/ARCHITECTURE.md` (genel bakış) + `crates/<crate>/API.md` (dış sözleşme) + büyük modüller için `crates/<crate>/src/<modül>/ARCH.md` (`harness-core`, `harness-agent`, `workflow-core`, `repl-core`, `harness-diag`, `worker`, `worker-lite`, `server`, `client`). Her doküman `<!-- synced_at: <sha> -->` ile başlar; kapsamındaki dosyalar o SHA'dan sonra değiştiyse bayattır. Harita: kök `architecture.md` → "Documentation Map".
- **Açık İşler & Fikirler:** `TODO.md` ve `todo/info.md` (`todo/açık/`, `todo/biten/`, `todo/fikir/`)
- **Bilinen Hatalar:** `bug/` klasörü (her hata ayrı `NNN-*.md`; kurallar `bug/README.md`, düzeltilip doğrulanan hatanın dosyası silinir)
- **Detaylı Tasarım Planları:** `docs/orchestrator_architecture_plan.md`, `docs/design_loop_plan.md`, `docs/telegram_api_plan.md`
- **Ajan CLI Rehberi:** `mini_harness -h agent` (`src/agent_help.rs`)

### Workspace Yapısı (10 Rust crate + Vue 3 Web UI)
| Crate / Dizin | Sorumluluk | Kritik Sınır |
|---|---|---|
| `crates/harness-core` | Çekirdek araçlar (`ls`, `read`, `edit`, `search`, `shell`/`bwrap`), `WorkspaceGuard`, `ScopeSet`, `TaskLease` v2, `httpc`, `redact`, `fleet/proto`, `fleet/identity`, `paths` | Ağır ACP/UI bağımlılığı yok |
| `crates/workflow-core` | Saf Sans-IO durum makineleri (`Workflow` trait, `direct`, `design_loop/*`) | Sıfır I/O, sıfır iç crate bağımlılığı |
| `crates/harness-agent` | ACP istemci & süreç havuzu (`acp/`), backend presetleri (`backends/`: agy, claude, opencode, codex), `accounts/` (izole hesaplar + usage + router; aileler claude/agy/chatgpt), `skills/`, `oneshot`, `tools/{subagent,subagent_broker,roles,role_catalog,scope,design}`, `fleet/ctl/*` | `worker-lite` buraya **asla** bağlanmaz |
| `crates/worker` | Fleet worker düğümü (`fleet/worker/*`), PTY shell, `subdir` kısıtı, `worker --pair` | `default-features = false` (`acp` olmadan) derlenmeli |
| `crates/worker-lite` | ACP'siz hafif/izole worker ikilisi | `skills=false`, `scope=false`, `harness-agent` yok |
| `crates/server` | Fleet sunucusu (`fleet/server/*`, `fleet/tokens/*`, `fleet/pairing`), Admin HTTP/WS/SSE (`admin/api/*`, `admin/agent/*`, `rbac`, `totp`, `oidc`), `main_agent/*`, `telegram/*`, `projects`, `provision` | `MainAgentHub` asla `admin_events_tx`'e abone olmaz |
| `crates/client` | REPL (`repl/*`), Neovim stdio bridge (`nvim_bridge/*`), `nvim/*.lua`, `admin_http`, `main_client`, `design` | Token'lar asla Lua'ya veya `argv`'ye geçmez |
| `crates/repl-core`, `crates/harness-diag` | Ortak REPL/onay kuyruğu ve tanılama | Hafif yardımcı crate'ler |
| `src/` | Birleşik `mini_harness` CLI (`main.rs`, `account_cli.rs`, `agent_help.rs`) | |
| `web/` | Vue 3 Admin Web UI (`web/dist/index.html` sunucuya gömülü) | `bun run build` ile derlenir |

---

## 2. Proje Yönetimi & Model Delegasyon Stratejisi

### Rol Dağılımı
1. **Opus (`claude -p --model opus --permission-mode plan --allowedTools "Read,Glob,Grep"`):**
   - **Yalnızca** mimari tasarım, güvenlik sınırları, risk/tehdit analizi ve son güvenlik denetimi için kullanılır.
   - **Asla** kodlama veya test yazımı için kullanılmaz.
2. **Sonnet (`claude -p --model sonnet`):**
   - API / veri tipi / trait / RPC sözleşmelerinin kesinleştirilmesi.
   - Crate bazlı Middle Manager rolü (planlama, kod inceleme, orta/büyük kodlama, tüm birim/entegrasyon testleri).
3. **Haiku (`claude -p --model haiku`):**
   - Küçük/mekanik kodlama görevleri, visibility (`pub(super)`) geçişleri, log/dosya tarama, doküman güncelleme.

### `mini_harness` ile Crate Middle Manager & Subagent Orkestrasyonu
Bu projede dogfooding olarak doğrudan `mini_harness` CLI'ı üzerinden de Middle Manager ve subagent çalıştırılabilir (hızlı referans: `mini_harness -h agent`):

- **Crate Bazlı Kalıcı Sonnet Middle Manager:** Her crate (`harness-core`, `harness-agent`, `worker`, `server`, `client`, `workflow-core`) için ayrı bir kalıcı oturum başlatıp sonraki görevlerde `-r <session_id>` ile **aynı sohbet bağlamından** devam et:
  ```bash
  # İlk görev (oturum ID'sini `mini_harness history` ile al ve sakla)
  CLAUDE_ACP_CMD=/path/to/claude-agent-acp \
  mini_harness --backend claude --model sonnet --cwd /home/efe/projeler/mini_harness \
    --permission auto-all --output-filter clean -p "<crate-scoped prompt>"

  # Aynı crate Middle Manager'ına devam
  CLAUDE_ACP_CMD=/path/to/claude-agent-acp \
  mini_harness --backend claude --model sonnet --cwd /home/efe/projeler/mini_harness \
    --permission auto-all --output-filter clean -r <session_id> -p "<yeni görev>"
  ```
- **Zorunlu Subagent Delegasyonu & Kota Dağıtımı (Kalıcı Kural):**
  - Proje Yöneticisi / Middle Manager oturumları tüm inceleme, tasarım ve kodlamayı tek bir oturumda (tek hesabın 5 saatlik kotasını tüketerek) monolitik olarak yapmaz; işleri `subagent` MCP aracıyla rol bazlı alt ajanlara delege eder: `fast` (hızlı tarama/arama/özet), `designer` (mimari/şartname/prompt/UI tasarımı), `coder` (kodlama ve testler), `advisor` (kıdemli teknik inceleme/ikinci görüş/risk analizi), `research` (yerel web araştırması).
  - Tüm rol çağrıları `role_candidates.json` + kota-ağırlıklı failover (`cache_robin`) üzerinden hesaplar arasında dağıtılır.
  - Sıralı işler için `resume_session` ile mevcut işçi yeniden kullanılır; yalnızca paralel görevler için yeni işçi açılır.
- **Harici CLI `-p` Kuralı (Kalıcı Kural):**
  - Hiçbir yönetici veya ajan kendi inisiyatifiyle shell/bash üzerinden harici ajan CLI'ı `-p` ile (`agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) çalıştırmaz.
  - Harici CLI `-p` çağrısı **yalnızca** kullanıcı/prompt açıkça istediğinde (ör. "şu ajanı şu komutla dene") yapılır; diğer tüm delegasyonlar `subagent` aracıyla yapılır.
- **İç Subagent Çağrıları (`subagent` MCP aracı):**
  - Middle Manager kendi oturumu içinden `subagent(role="fast"|"coder"|"designer"|"advisor"|"research", prompt="...")` ile işçi başlatıp `wait` / `status` / `cancel` / `message` ile yönetebilir; bir alt ajanın üst düzey teknik danışmana erişmesi için `advisor=true` + `action="advise"` veya doğrudan `role="advisor"` kullanılır.
  - Çalışan arka plan işçisine yön vermek için `subagent(action="message", job_id="...", prompt="...", mode="queue"|"steer"|"interrupt")`: `queue` (varsayılan) tur bitince otomatik işlenir (çoklu mesaj tek turda birleştirilir); `steer` sonraki araç çağrısı sonucuna `<queued_messages>` bloğu olarak enjekte edilir; `interrupt` çalışan turu iptal edip aynı oturumda (`session/load`/resume) mesajla devam eder (boşta ise kuyruğa alır). `status` çıktısı `queued=N` gösterir. `subagent` ayrıca opt-in `inbox(action="peek"|"read")` aracıyla çalışan ajanın bekleyen kuyruk/steer mesajlarını okumasına izin verir.
  - Paralel subagent'lara **her zaman ayrık dosya kümeleri** ver (aynı dosyada edit çakışmasını önle).
  - Aynı backend'deki paralel subagent'lar havuzdaki ACP sürecini `session_cap` (`5`) sınırına kadar paylaşır.
- **Öğrenilen Sınırlama (Önemli):** `mini_harness` içinden açılan `subagent` varsayılan `auto-read` modundaysa dosya yazma/düzenleme çağrıları reddedilebilir veya onay bekleyip takılabilir; `bwrap` sandbox `$HOME`'u çalışma dizinine yönlendirip host `~/.cargo` ve `~/.rustup`'ı salt-okunur bağlar (`CARGO_HOME` / `RUSTUP_HOME` otomatik ayarlanır, XDG dizinleri `/tmp` tmpfs'ine gider) — çevrimdışı `cargo check`/`cargo test` sandbox içinde çalışır, ancak ağ gerektiren bağımlılık indirmeleri host shell'den yapılmalıdır. Yazma yapan mekanik Haiku görevleri takılırsa dışarıdan paralel `claude -p --model haiku --allowedTools "Read,Edit,Write,Glob,Grep" -- '<prompt>'` ile devam et.

### Kota & Paralellik Disiplini
- **Claude içinde `Bash` açma:** `claude -p` çağrılarında yalnızca `--allowedTools "Read,Edit,Write,Glob,Grep" -- '<prompt>'` ver; `cargo`, `bun`, `git` ve test komutlarını her zaman dışarıdan kendin çalıştır. (Not: `--` ayırıcısı zorunludur, aksi halde prompt `--allowedTools` argümanı sanılır.)
- **Ayrık crate'lerde paralel, aynı crate'te seri çalış:** Farklı crate'lerde sıfır dosya çakışmasıyla paralel ajan çalıştırılabilir; aynı crate içindeki bir dosyayı aynı anda iki ajana verme.
- **Godfile bölme kuralı:** Büyük dosyaları Rust 2018 sibling modül yapısıyla (`foo.rs` + `foo/<submod>.rs`) böl. Önce scratch dizinine snapshot al, kesin satır aralıklarını Python scriptiyle birebir kes (asla binlerce satırı elle yeniden yazma), `pub use` re-export'larla dış yolları koru, private yardımcıları en fazla `pub(super)` yap ve `cargo fmt` çalıştır.
- **Asla yıkıcı git komutu çalıştırma:** `git checkout`, `git restore`, `git stash`, `git reset --hard` kullanma; çalışma ağacında başka paralel değişiklikler olabilir.

---

## 3. Güvenlik Değişmezleri (Asla Kırılmayacaklar)

1. **Sır Hijyeni:**
   - `mht_*` token'ları, `TG_BOT_TOKEN`, `admin.token`, `ctl.token`, OAuth `accessToken`/kodları, `.credentials.json`, DeepSeek API key veya `serve.toml` sırları **asla** stdout, log, `audit.jsonl`, Telegram mesajı, SSE, history veya `MEMORY.md` içine yazılmaz.
   - Tüm dış sınır çıktıları `harness_core::fleet::redact::redact_secrets` süzgecinden geçer.
   - `TokenStoreInner`, `CliTokenEntry`, `PersistedStore` asla `pub(super)`'dan geniş olmaz; `constant_time_eq` kontrolleri asla `==` ile değiştirilmez.
   - **Çalışma Dizini Sır Dosyası Koruması (`crates/harness-core/src/tools/secrets.rs`):** Varsayılan red listesi (`.env`, `.env.*`, `*.pem`, `*.key`, `.credentials.json`, `serve.toml`, `admin.token`, `ctl.token`, `tg_bot.token`, `**/accounts/**`) `read`, `search`, `edit` ve worker `files/read` tarafından açık bir `"secret file"` hatasıyla reddedilir, `search` dizin taramasında `respect_ignore=false` olsa bile atlanır (`ls` yalnızca dosya adını gösterebilir, içeriğini asla), ve `bwrap` içinde düzenli dosyalar `--ro-bind /dev/null`, dizinler `--tmpfs` ile maskelenir. Proje içi `.mini_harness/secrets.json` yalnızca ek `deny` deseni ekleyebilir (salt eklemeli, yazma korumalı ve `bwrap` içinde `--ro-bind`); `allow` istisnaları yalnızca insan-sahipli host `<config>/secret_policy.json` üzerinden tanımlanır.
2. **İnsan-Only Mutasyon Sınırları:**
   - **Hesap Profilleri (`accounts/`):** `add`/`remove`/`enable`/`disable`/`tag`/login yalnızca insan (CLI, Telegram private Admin DM + step-up, Web Admin + step-up) tarafından yapılır. LLM/MainAgent/subagent asla hesap değiştiremez veya credential dizinine erişemez.
   - `WorkspaceGuard::check_scope`, `allow_outside=true` dahil olmak üzere `<data>/accounts` yolunu her zaman reddeder; harness shell sandbox'ı hesap kökü maskesini korur. Ajan CLI süreçleri varsayılan olarak `dotfiles` modunda çalışır: Claude ve Codex yapılandırma ortam değişkenlerini kullanır, `agy` profilini `~/.gemini` konumuna bağlamak için `bwrap` gerektirir, `dotfiles` modu `tmpfs` maskesi eklemez ve aynı kullanıcı olarak çalışan yerel araçlar diğer profilleri okuyabilir.
   - `strict` modu profiller kayıtlıyken hesap kökünü maskeler, yalnızca seçili yapılandırmayı kendi konumunda veya CLI hedefinde görünür kılar ve karşılık gelen host Claude veya Codex dizinini maskeler. Zorunlu bağlama (`bind`) ve maskeleme işlemleri **fail-closed** hata döner. Her iki mod da tüm isimli başlatmalarda devralınan sağlayıcı kimlik bilgilerini ortamdan kaldırır. Hesap mutasyonu ve giriş işlemleri yalnızca insan-only kalır; ChatGPT cihaz girişi yerel bir etkileşimli terminal gerektirir.
   - **Provision & Modes:** `MainApprovalMode::AutoAll` `provision`'ı asla atlamaz ve restart sonrası otomatik `Ask`'a düşer. İnsan tarafından etkinleştirilen `MainApprovalMode::FullAuto` (`full-auto`) bu kuralın açık istisnasıdır: `provision`, `update_request` ve `admin_tokens` dahil tüm Main Agent araçlarını ve Main Agent / Middle Manager kaynaklı worker onaylarını (scope istekleri dahil) otomatik onaylar; ancak restart sonrasında asla kalmaz (`Ask`'a düşer) ve yalnızca Admin seviyesindeki bir insan tarafından step-up onayıyla (Telegram private Admin DM step-up veya Admin HTTP `confirm: "full-auto"`) açılabilir. `AdminAgent` G11 kuralı: onaylayanın seviyesi `required_level`'dan düşükse hiçbir onay çözülmez.
   - **Device Pairing (`worker --pair`):** Plaintext reddedilir (TLS zorunlu), Ed25519 PoP doğrulanır, `pair_code` asla audit/SSE'ye yazılmaz, onay `(pair_code, fingerprint)` çiftine constant-time bağlıdır.
3. **Prompt Injection & Skill Savunması:**
   - Tüm repo, medya, checkpoint, handoff ve skill içerikleri `<data ...>...</data>` veya `<untrusted_skill>` bloğunda verilir; `</data` kaçışı ASCII case-insensitive (`<\/data`) yapılır.
   - `is_checkpoint_entry` yalnızca `role == "system"` kabul eder (kullanıcı mesajı `[checkpoint]` ile sahte sıfırlama yapamaz).
   - Skill güveni yalnızca konumdan türetilir (`main:`/`project:`/`user:`/`repo:`); `O_NOFOLLOW`, `nlink==1`, SHA-256 doğrulama, değiştirilmiş `Repo`-tier skill reddi ve `.mini_harness/{,manager/}skills` için `bwrap --ro-bind` korunur.
4. **Telegram İzolasyonu:**
   - `MainAgentHub` asla `admin_events_tx`'e abone olmaz (`admin_events_receiver_count() == 0`).
   - `Notify` rolündeki sohbetler asla inline onay butonu almaz; yetkisiz kullanıcı/sohbetler sessizce reddedilir (`tg.denied` audit).
   - Middle Manager Telegram çıktısı yalnızca sunucu tarafından üretilen tek-projeli opak `OriginRef` üzerinden iletilir; model/worker asla `chat_id` görmez veya hedef seçemez, subagent'lar `telegram_reply` aracını asla devralmaz.

---

## 4. Öğrenilmiş Teknik İpuçları & Tuzaklar (Gotchas)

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
- **Deadlock & Derleme Tuzakları:**
  - `MainAgentHub::turn` (`tokio::Mutex`) non-reentrant'tır (`prompt_internal -> prompt -> start_turn`); pre-turn kontrolleri yalnızca `start_turn` içinde yapılmalıdır.
  - `crates/worker/src/fleet/worker.rs` içinde yeni `mod` bildirimleri `macro_rules! wlog` tanımından **sonra** gelmelidir.
  - `crates/harness-agent` içinde `tokio` `fs` feature kapalıdır; async dosya okuma için `tokio::task::spawn_blocking` kullan.
  - `crates/harness-agent/src/tools/subagent_broker.rs` içindeki `token_matches` XOR fold'u ve 4 `is_loopback` kontrolü ile `cfg(unix)`/`cfg(not(unix))` dalları korunmalıdır.

---

## 5. Zorunlu Doğrulama Kapıları & Canlı Kurulum

Her değişiklikten sonra aşağıdaki kapıları sırayla doğrula:
```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo check -p worker --no-default-features
cargo check -p worker-lite
cargo test -p <etkilenen-crate> --quiet   # büyük değişikliklerde: cargo test --workspace
```
- **Web UI değişikliği varsa:** `cd web && bun run build` (`web/dist/index.html` güncellenir).
- **Neovim UI değişikliği varsa:** Headless Lua testleri (`crates/client/nvim/tests/run.lua`) ve gerekirse PTY + `mini_harness ui --debug-cinema=<path> -- -S <driver.lua>` etkileşimli smoke testi.
- **Doc değişikliği varsa:** `mini_harness docs check`.
- **Canlı `efeserver` kurulumu (atomik binary değişimi):**
  ```bash
  cargo build --release -p mini_harness -p worker-lite
  cp target/release/mini_harness ~/.local/bin/mini_harness.new && mv ~/.local/bin/mini_harness.new ~/.local/bin/mini_harness
  cp target/release/worker-lite ~/.local/bin/worker-lite.new && mv ~/.local/bin/worker-lite.new ~/.local/bin/worker-lite
  systemctl --user restart mini-harness-serve.service mini-harness-worker.service
  systemctl --user is-active mini-harness-serve.service mini-harness-worker.service
  ```
- **Operasyonel Not:** `kpss-ilan-bot.service` Telegram `409 Conflict` olmaması için kapalı tutulur.

---

## 6. Onay Kısıtları (`todo/fikir/`)

`todo/info.md` kuralları gereği `todo/fikir/` dizinindeki (**ONAYSIZ BAŞLAMA** işaretli) hiçbir maddeye (örn. **Büke + `efevm` Dinamik Mod Sistemi**, **MainAgent Bilgi Bankası / Wiki**, **Otomatik Bug Report → Fix → Self-Update Döngüsü**) kullanıcı açıkça onay vermeden tasarım, kodlama veya bağımlılık ekleme işlemine **asla başlama**.
