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

### Workspace Yapısı (10 Rust crate)
| Crate / Dizin | Sorumluluk | Kritik Sınır |
|---|---|---|
| `crates/harness-core` | Çekirdek araçlar (`ls`, `read`, `edit`, `search`, `shell`/`bwrap`), `WorkspaceGuard`, `ScopeSet`, `TaskLease` v2, `httpc`, `redact`, `fleet/proto`, `fleet/identity`, `paths` | Ağır ACP/UI bağımlılığı yok |
| `crates/workflow-core` | Saf Sans-IO durum makineleri (`Workflow` trait, `direct`, `design_loop/*`) | Sıfır I/O, sıfır iç crate bağımlılığı |
| `crates/harness-agent` | ACP istemci & süreç havuzu (`acp/`), backend presetleri (`backends/`: agy, claude, opencode, codex), `accounts/` (izole hesaplar + usage + router; aileler claude/agy/chatgpt), `skills/`, `oneshot`, `tools/{subagent,subagent_broker,roles,role_catalog,scope,design}`, `fleet/ctl/*` | `worker-lite` buraya **asla** bağlanmaz |
| `crates/worker` | Fleet worker düğümü (`fleet/worker/*`), PTY shell, `subdir` kısıtı, `worker --pair` | `default-features = false` (`acp` olmadan) derlenmeli |
| `crates/worker-lite` | ACP'siz hafif/izole worker ikilisi | `skills=false`, `scope=false`, `harness-agent` yok |
| `crates/server` | Fleet sunucusu (`fleet/server/*`, `fleet/tokens/*`, `fleet/pairing`), Admin HTTP/SSE (bearer-only; `admin/api/*`, `admin/agent/*`, `rbac`, `device_owners`), `main_agent/*`, `telegram/*`, `projects`, `provision` | `MainAgentHub` asla `admin_events_tx`'e abone olmaz |
| `crates/client` | REPL (`repl/*`), Neovim stdio bridge (`nvim_bridge/*`), `nvim/*.lua`, `admin_http`, `main_client`, `design` | Token'lar asla Lua'ya veya `argv`'ye geçmez |
| `crates/repl-core`, `crates/harness-diag` | Ortak REPL/onay kuyruğu ve tanılama | Hafif yardımcı crate'ler |
| `src/` | Birleşik `mini_harness` CLI (`main.rs`, `account_cli.rs`, `agent_help.rs`) | |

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
- **Claude içinde `Bash` açma:** `claude -p` çağrılarında yalnızca `--allowedTools "Read,Edit,Write,Glob,Grep" -- '<prompt>'` ver; `cargo`, `git` ve test komutlarını her zaman dışarıdan kendin çalıştır. (Not: `--` ayırıcısı zorunludur, aksi halde prompt `--allowedTools` argümanı sanılır.)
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
   - **Hesap Profilleri (`accounts/`):** `add`/`remove`/`enable`/`disable`/`tag`/login yalnızca insan (CLI veya step-up'lı yetkili Telegram private Admin DM akışı) tarafından yapılır. LLM/MainAgent/subagent asla hesap değiştiremez veya credential dizinine erişemez. Admin HTTP hesap rotaları yalnızca özet ve strateji ayarı sunar; profil mutasyonu/login sunmaz.
   - `WorkspaceGuard::check_scope`, `allow_outside=true` dahil olmak üzere `<data>/accounts` yolunu her zaman reddeder; harness shell sandbox'ı hesap kökü maskesini korur. Ajan CLI süreçleri varsayılan olarak `dotfiles` modunda çalışır: Claude ve Codex yapılandırma ortam değişkenlerini kullanır, `agy` profilini `~/.gemini` konumuna bağlamak için `bwrap` gerektirir, `dotfiles` modu `tmpfs` maskesi eklemez ve aynı kullanıcı olarak çalışan yerel araçlar diğer profilleri okuyabilir.
   - `strict` modu profiller kayıtlıyken hesap kökünü maskeler, yalnızca seçili yapılandırmayı kendi konumunda veya CLI hedefinde görünür kılar ve karşılık gelen host Claude veya Codex dizinini maskeler. Zorunlu bağlama (`bind`) ve maskeleme işlemleri **fail-closed** hata döner. Her iki mod da tüm isimli başlatmalarda devralınan sağlayıcı kimlik bilgilerini ortamdan kaldırır. Hesap mutasyonu ve giriş işlemleri yalnızca insan-only kalır; ChatGPT cihaz girişi yerel bir etkileşimli terminal gerektirir.
   - **Provision & Modes:** `MainApprovalMode::AutoAll` `provision`'ı asla atlamaz ve restart sonrası otomatik `Ask`'a düşer. İnsan tarafından etkinleştirilen `MainApprovalMode::FullAuto` (`full-auto`) bu kuralın açık istisnasıdır: `provision`, `update_request` ve `admin_tokens` dahil tüm Main Agent araçlarını ve Main Agent / Middle Manager kaynaklı worker onaylarını (scope istekleri dahil) otomatik onaylar; ancak restart sonrasında asla kalmaz (`Ask`'a düşer) ve yalnızca Admin seviyesindeki bir insan tarafından açılabilir: Telegram private Admin DM step-up onayı veya Admin bearer isteği `PUT /api/main/mode` ile tam olarak `confirm: "full-auto"`. `AdminAgent` G11 kuralı: onaylayanın seviyesi `required_level`'dan düşükse hiçbir onay çözülmez.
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

---

## 7. Genişletme Tarifleri

Her yeni yetenek önce tekil kayıt tablosuna eklenir; yüzeyler (CLI, MCP, ACP, Main/Admin Agent, Telegram, Neovim, `-h agent`) buradan türetilir. Kayıt üyeliği tek başına yetki vermez (§3 güvenlik değişmezleri korunur). Ayrıntılı kapsama denetimi: `docs/research/s13-coverage-audit.md`.

### 7.1 Çalışma Alanı Aracı (`workspace_tools!`)
1. `crates/harness-core/src/tools/<tool>.rs` (+ yeni dosyaysa `tools/mod.rs` `pub mod`): `#[derive(clap::Args, Deserialize, Serialize, JsonSchema)]` + `#[serde(deny_unknown_fields)]` argüman struct'ı ve yürütücü fonksiyon (`run_<tool>`).
2. `crates/harness-core/src/tools/workspace.rs` (`workspace_inventory!` → `workspace_tools!`): satır ekle — `Variant(Args [, cli: CliArgs => from_cli]) => { name, aliases, about, summary, output, access, group, surfaces: [Cli, LocalMcp, Acp, FleetWorker], worker_rule: Some(WorkerRule::...), project_remote: bool, bind: ... }`. Yeni `WorkerRule` gerekmiyorsa CLI (`WorkspaceCommand`), local MCP, ACP, worker/worker-lite, `-h agent` ve Main `worker_<tool>` otomatik türetilir.
- **Testler:** `harness-core/src/tools/workspace/tests.rs` (`remote_inventory_uses_unique_static_names`), `harness-agent/src/tools/mod.rs` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `worker/src/fleet/worker/tests.rs`, `server/src/ops/tests.rs` (`FROZEN_WORKER_PROXIES`), `src/agent_help.rs` (`documented_workspace_tools_match_surfaces_and_parse`).
- **Dokümanlar:** `crates/harness-core/{API,ARCHITECTURE}.md` (+ `project_remote: true` ise `crates/server/src/ops/ARCH.md`).

### 7.2 Ajan Aracı (`agent_tools!`)
1. `crates/harness-agent/src/tools/<tool>.rs`: `pub const <TOOL>_TOOL`, `schema() -> Value`, `run_<tool>(...)`.
2. `crates/harness-agent/src/tools/mod.rs`: `pub mod` / `pub use` (varsayılan araçsa `execute_tool_with_allowed` dalı).
3. `crates/harness-agent/src/tools/descriptor.rs` (`agent_tools!`): `default { "name" => (Access, schema), }` veya `extra { TOOL_CONST => (AgentOffer::..., plan_allowed, schema), }` (+ gerekiyorsa yeni `AgentOffer` varyantı).
4. `crates/harness-agent/src/acp/callbacks.rs` (`handle_extra_tool`) ve oturum-bağımlı ek araçsa `crates/harness-agent/src/mcp.rs` (`tools/call`): çalışma zamanı dağıtım/teklif bağlantısı.
- **Testler:** `harness-agent/src/tools/mod.rs` (`agent_inventory_preserves_names_order_and_schema_surfaces`), `tools/schemas.rs` (`schema_parity.json`), `acp/tests/descriptor_offers.rs`, `acp/permission_class.rs`, `worker/src/fleet/worker/tests.rs`.
- **Dokümanlar:** `crates/harness-agent/{API,ARCHITECTURE}.md`.

### 7.3 Sunucu Operasyonu (`server_ops!`)
1. `crates/server/src/main_agent/tools.rs` (veya `admin/tools.rs` + `admin/agent/tools.rs`): şema fonksiyonu ve `match name` yürütücü dalı.
2. `crates/server/src/ops/policy.rs`: mevcut sınıflandırıcılar yetmiyorsa `read_only` / `approval` / `auto_safe` fonksiyonları.
3. `crates/server/src/ops/catalog.rs` (`server_ops!`): `{ id: "server.<name>", name, surfaces: &[SurfaceExposure { surface, condition, schema }], admin_base, is_main_orchestration, read_only, approval, auto_safe, auto_mode }` (`Default` yok — eksik politika derlenmez; `worker_` öneki yasaktır).
4. Ön-doğrulama gerekiyorsa `main_agent/tools.rs` (`prevalidate_tool_call`) veya `admin/agent/helpers.rs` (`validate_admin_tool_args`).
- **Testler:** `crates/server/src/ops/tests.rs` (`catalog_validates_...`, `profile_names_parity`/`FROZEN_MAIN_STATIC`, `schemas_json_parity`, `read_only_classification_parity`, `approval_classification_parity`, `main_approval_mode_parity_and_default_auto_all_coverage`, `schema_action_enums_and_descriptions_match_registries`), `main_agent/mod.rs` ve `admin/agent.rs` direktif parite testleri.
- **Dokümanlar:** `crates/server/src/ops/ARCH.md`, `crates/server/{API,ARCHITECTURE}.md`.

### 7.4 Backend (`register_backends!`)
1. `crates/harness-agent/src/backends/<name>.rs`: `BackendProvider` impl + `pub static <NAME>_BACKEND`.
2. `crates/harness-agent/src/backends/mod.rs`: `pub mod <name>;`.
3. `crates/harness-agent/src/backends/catalog.rs` (`register_backends!`): `Variant => (<mod>::<NAME>_BACKEND, Role::Primary(rank) | Role::Adapter(Primary), picker, family)`. (Ayrıca geçici olarak `backends/selection.rs` `cap_ids`/`agent_help_ids`, `client/src/nvim_bridge/admin.rs` rozet haritası ve `client/nvim/picker/preview.lua` ipucu listesini kontrol et.)
- **Testler:** `harness-agent/src/backends/catalog.rs` (`backend_orders_and_default`, `aliases_and_role_ids_match_...`), `backends/selection.rs` (`settings_and_cap_aliases_...`, `choices_keep_legacy_display_order`), `src/agent_help.rs` (`documented_backends_and_codex_metadata_match_registries`).
- **Dokümanlar:** `crates/harness-agent/{API,ARCHITECTURE}.md`, `architecture.md`.

### 7.5 Hesap Ailesi (`register_account_families!`)
1. `crates/harness-agent/src/accounts/families/<name>.rs`: `AccountFamily` impl + `AccountFamilySpec` + `pub static <NAME>_FAMILY`.
2. `crates/harness-agent/src/accounts/families/mod.rs`: `mod <name>; pub use <name>::<NAME>_FAMILY;`.
3. `crates/harness-agent/src/accounts/family.rs` (`register_account_families!`): `Variant => families::<NAME>_FAMILY` (+ backend bağlantısı için `backends/catalog.rs` içinde `Some(AccountBackend::Variant)`; `src/account_cli.rs` ve `server/telegram` ek düzenleme gerektirmez).
- **Testler:** `harness-agent/src/accounts/family.rs`, `accounts/tests.rs` (S11 freeze/sözleşme testleri), `backends/selection.rs` (`telegram_account_family`, `remote_account_families`), `server/src/telegram/accounts.rs`.
- **Dokümanlar:** `crates/harness-agent/src/accounts/ARCH.md`, `crates/harness-agent/API.md`.

### 7.6 Ayar (`SETTINGS_DESCRIPTORS`)
1. `crates/harness-agent/src/settings.rs`: `HarnessSettings` alanı ve varsayılanı.
2. `crates/harness-agent/src/settings/schema.rs`: `SETTINGS_DESCRIPTORS` içine `SettingDescriptor` satırı (`editable_surfaces`, `human_only`, `applies`, `reset`) ve kullanıcıya dönükse `effective_json_value` dalı. Telegram `/settings` ve `nvim_bridge/settings.rs` otomatik türetilir.
3. Yüzeye göre ek yerler: `AdminApi` ise `crates/server/src/admin/main_api.rs` (`config_view` + `apply_config_patch`); Neovim önyükleme yedeği için `crates/client/nvim/dashboard/settings_model.lua` (`M.FALLBACK_SCHEMA`); REPL `/settings` için `client/src/repl/local_cmds.rs` + `repl-core/src/slash.rs` (`SETTINGS_WORDS`).
- **Testler:** `harness-agent/src/settings/schema.rs` (`every_harness_settings_field_has_a_unique_descriptor`, `surface_inventories_and_defaults_are_frozen`, `validation_and_reset_semantics_per_surface`), `server/src/admin/main_api.rs` (`config_patch_matches_admin_api_schema_descriptors`), Neovim için `crates/client/nvim/tests/run.lua`.
- **Dokümanlar:** `crates/harness-agent/API.md` (+ etkilenen yüzey `ARCH.md`).

### 7.7 Main Event Türü (`main_events!`)
1. `crates/harness-wire/src/main_events.rs`: `#[serde(default)]` payload struct + `main_events!` satırı (`Variant => ("kind_name", PayloadStruct)`).
2. `crates/server/src/main_agent/mod.rs`: `hub.publish(MainEventBody::Variant(...))` (veya `FleetEvent` ise `spawn_forwarders`; `AdminAgent` olayları `from_parts` ile jenerik iletilir — iletilen alanlar struct'ta tanımlı olmalıdır).
3. İstemcide gösterilecekse `crates/client/src/main_client.rs` (`MainEvent` + `parse_main_event`) ve `crates/client/src/nvim_bridge/orchestrator.rs`.
- **Testler:** `crates/harness-wire/tests/main_event_fixtures.rs` (`frozen_payloads_round_trip`), `crates/server/src/main_agent/event_tests.rs` (`typed_hub_payloads_match_frozen_json`, `forwarder_passes_every_admin_kind_through_unchanged`, `main_hub_never_subscribes_admin_events_tx`), `crates/client/src/main_client.rs`.
- **Dokümanlar:** `crates/harness-wire/API.md`, `crates/server/src/main_agent/ARCH.md`.

### 7.8 Wire DTO Alanı (`harness-wire`)
1. `crates/harness-wire/src/<mod>.rs` (örn. `tokens.rs` `TokenView`, `fleet_alert.rs` `FleetAlert`): alanı `#[serde(default)]` (opsiyonelse `skip_serializing_if`) ile ekle; `worker-lite` bağımlılık grafiğine `harness-wire` sokma.
2. `crates/server/` içindeki kurucuda alanı doldur (`crates/client/src/admin_http.rs` paylaşılan tipi doğrudan çözümler; yalnızca yeni UI gösterimi için `nvim_bridge/` güncellenir).
- **Testler:** `crates/harness-wire/tests/token_fixtures.rs` (`managed_view`, `cli_view`, `full_view`, `LEGACY_JSON`), `crates/server/src/admin/api/audit_helper_tests.rs` (`sanitize_fleet_alert_*`).
- **Dokümanlar:** `crates/harness-wire/API.md`.

### 7.9 Kayıttan Üretilen Prompt Metni (S7b)
- Araç/operasyon/backend/aksiyon listelerini prompt metnine **asla elle yazma**; `ops::profile_tool_names`, `main_tool_names`, `WORKSPACE_TOOL_DESCRIPTORS`, `SUBAGENT_ROLES`, `SubagentAction::ALL` veya S8 katalog yardımcılarından `LazyLock`/render fonksiyonuyla üret (`workflow-core` sıfır iç bağımlılık kuralı nedeniyle `OrchestrationPromptParams` / `DesignPromptConfig` ile dışarıdan alır).
- **Testler:** `server/src/main_agent/mod.rs` (`main_directive_lists_exactly_the_main_profile_tools`), `server/src/admin/agent.rs` (`admin_directive_lists_exactly_the_active_mcp_profile_tools`), `server/src/telegram/project_route.rs` (`project_manager_directive_has_registry_parity_and_data_envelope`), `harness-agent/src/tools/subagent/tests.rs`, `src/agent_help.rs`.
- **Dokümanlar:** Etkilenen modülün `ARCH.md` dosyası.

### 7.10 Ortak Doğrulama & Doküman Kapıları
- Her genişletmeden sonra §5 kapılarını çalıştır (`cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo check -p worker --no-default-features`, `cargo check -p worker-lite`, ilgili `cargo test -p ...`, Lua dokunulduysa `crates/client/nvim/tests/run.lua`) ve `mini_harness docs check` ile `<!-- synced_at: <sha> -->` bayatlığını doğrula.
