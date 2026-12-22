# AGENTS.md — `mini_harness` Proje Yönetimi & Mühendislik Rehberi

Bu dosya, `mini_harness` deposunda çalışan tüm AI ajanları (Lead Orchestrator, Middle Manager, Coder, Reviewer) için tek doğruluk kaynağıdır. Kod tabanında değişiklik yapmadan önce bu kuralları ve değişmezleri izle.

---

## 1. Proje Haritası & Dokümantasyon Giriş Noktaları

Mimariyi tahmin etmek yerine önce ilgili dokümanları oku:
- **Kök Mimari:** `architecture.md`
- **Crate Mimarileri:** `crates/<crate>/ARCHITECTURE.md` (genel bakış) + `crates/<crate>/API.md` (dış sözleşme) + büyük modüller için `crates/<crate>/src/<modül>/ARCH.md` (`harness-core`, `harness-agent`, `workflow-core`, `repl-core`, `harness-diag`, `worker`, `worker-lite`, `server`, `client`). Her doküman `<!-- synced_at: <sha> -->` ile başlar; kapsamındaki dosyalar o SHA'dan sonra değiştiyse bayattır. Harita: kök `architecture.md` → "Documentation Map".
- **Açık İşler & Fikirler:** `TODO.md` ve `todo/info.md` (`todo/açık/`, `todo/biten/`, `todo/fikir/`)
- **Bilinen Hatalar:** `bug/` klasörü (her hata ayrı `NNN-*.md`; kurallar `bug/README.md`, düzeltilip doğrulanan hatanın dosyası silinir)
- **Güncel Tasarım/Karar Kayıtları:** `docs/architecture_design.md`, `docs/sql_store_architecture.md`, `docs/research/` (redesign `s*-*.md` karar kayıtları). **Arşiv:** `docs/archive/` tamamlanmış planlar ve eski raporlardır (ör. orchestrator, design loop, Telegram API planları); yalnızca tarihçe içindir, kod ve crate dokümanlarıyla çelişirse onlar geçerlidir.
- **Ajan CLI Rehberi:** `mini_harness -h agent` (`src/agent_help.rs`)
- **Ajan Parça Dokümanları (`docs/agents/`):** Bu dosya her oturumda yüklenen kısa çekirdektir; uzun ayrıntılar linkli parçalardadır ve parçalar birbirine link verebilir. `AGENTS.md`'ye bilgi eklemeden önce **[docs/agents/agents-md-kurallari.md](docs/agents/agents-md-kurallari.md)** kurallarını oku.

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

### Rol Dağılımı (`subagent` / `--role`)
1. **`designer`:** Planlama ve delegasyon yapan yönetici rolüdür; **kodlama yapmaz**. Büyük veya çok dosyalı işler `designer` yöneticisine verilir.
2. **`coder`:** Küçük dilimler (1–3 dosya) üzerinde kodlama ve test yazımı.
3. **`fast`:** Tarama, arama, özetleme ve mekanik düzenlemeler.
4. **`advisor`:** Kıdemli teknik inceleme, ikinci görüş ve risk analizi.
5. **`research`:** Yerel web araştırması.

### `mini_harness` ile Orkestrasyon (özet)
- **Zorunlu subagent delegasyonu:** Yönetici/Middle Manager işi tek oturumda monolitik yapmaz; `subagent` aracıyla `fast` / `designer` / `coder` / `advisor` / `research` rollerine delege eder. Rol çağrılarında backend/model sabitlenmez; kota router'ı (`role_candidates.json` + `cache_robin`) dağıtır.
- **Harici CLI `-p` kuralı:** `agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p` yalnızca kullanıcı/prompt açıkça istediğinde çalıştırılır.
- **Paralel subagent'lara her zaman ayrık dosya kümeleri** ver.
- Komut örnekleri, kalıcı crate oturumları (`-r`), `message` modları (`queue`/`steer`/`interrupt`), `inbox` ve sandbox sınırlamaları: **[docs/agents/orkestrasyon.md](docs/agents/orkestrasyon.md)**.

### Kota & Paralellik Disiplini
- **Subagent'lar `cargo`/`git` çalıştırmaz:** Doğrulama kapılarını (`cargo`, `git`, testler) her zaman host oturumunda kendin çalıştır.
- **Ayrık crate'lerde paralel, aynı crate'te seri çalış:** Farklı crate'lerde sıfır dosya çakışmasıyla paralel ajan çalıştırılabilir; aynı crate içindeki bir dosyayı aynı anda iki ajana verme.
- **Godfile bölme kuralı:** Büyük dosyaları Rust 2018 sibling modül yapısıyla (`foo.rs` + `foo/<submod>.rs`) böl. Önce scratch dizinine snapshot al, kesin satır aralıklarını Python scriptiyle birebir kes (asla binlerce satırı elle yeniden yazma), `pub use` re-export'larla dış yolları koru, private yardımcıları en fazla `pub(super)` yap ve `cargo fmt` çalıştır.
- **Asla yıkıcı git komutu çalıştırma:** `git checkout`, `git restore`, `git stash`, `git reset --hard` kullanma; çalışma ağacında başka paralel değişiklikler olabilir.

---

## 3. Güvenlik Değişmezleri (Asla Kırılmayacaklar)

1. **Sır Hijyeni:**
   - `mht_*` ve `mhu_*` token'ları, `TG_BOT_TOKEN`, `admin.token`, `ctl.token`, OAuth `accessToken`/kodları, `.credentials.json`, DeepSeek API key veya `serve.toml` sırları **asla** stdout, log, `audit.jsonl`, Telegram mesajı, SSE, history veya `MEMORY.md` içine yazılmaz.
   - Tüm dış sınır çıktıları `harness_core::fleet::redact::redact_secrets` süzgecinden geçer.
   - `TokenStoreInner`, `CliTokenEntry`, `PersistedStore` asla `pub(super)`'dan geniş olmaz; `constant_time_eq` kontrolleri asla `==` ile değiştirilmez.
   - **Çalışma Dizini Sır Dosyası Koruması (`crates/harness-core/src/tools/secrets.rs`):** Varsayılan red listesi (`.env`, `.env.*`, `*.pem`, `*.key`, `.credentials.json`, `serve.toml`, `admin.token`, `ctl.token`, `tg_bot.token`, `**/accounts/**`) `read`, `search`, `edit` ve worker `files/read` tarafından açık bir `"secret file"` hatasıyla reddedilir, `search` dizin taramasında `respect_ignore=false` olsa bile atlanır (`ls` yalnızca dosya adını gösterebilir, içeriğini asla), ve `bwrap` içinde düzenli dosyalar `--ro-bind /dev/null`, dizinler `--tmpfs` ile maskelenir. Proje içi `.mini_harness/secrets.json` yalnızca ek `deny` deseni ekleyebilir (salt eklemeli, yazma korumalı ve `bwrap` içinde `--ro-bind`); `allow` istisnaları yalnızca insan-sahipli host `<config>/secret_policy.json` üzerinden tanımlanır.
2. **İnsan-Only Mutasyon Sınırları:**
   - **Hesap Profilleri (`accounts/`):** `add`/`remove`/`enable`/`disable`/`tag`/login yalnızca insan (CLI veya step-up'lı yetkili Telegram private Admin DM akışı) tarafından yapılır. LLM/MainAgent/subagent asla hesap değiştiremez veya credential dizinine erişemez. Admin HTTP hesap rotaları yalnızca özet ve strateji ayarı sunar; profil mutasyonu/login sunmaz.
   - `WorkspaceGuard::check_scope`, `allow_outside=true` dahil olmak üzere `<data>/accounts` yolunu her zaman reddeder; harness shell sandbox'ı hesap kökü maskesini korur. Ajan CLI süreçleri varsayılan olarak `dotfiles` modunda çalışır: Claude ve Codex yapılandırma ortam değişkenlerini kullanır, `agy` profilini `~/.gemini` konumuna bağlamak için `bwrap` gerektirir, `dotfiles` modu `tmpfs` maskesi eklemez ve aynı kullanıcı olarak çalışan yerel araçlar diğer profilleri okuyabilir.
   - `strict` modu profiller kayıtlıyken hesap kökünü maskeler, yalnızca seçili yapılandırmayı kendi konumunda veya CLI hedefinde görünür kılar ve karşılık gelen host Claude veya Codex dizinini maskeler. Zorunlu bağlama (`bind`) ve maskeleme işlemleri **fail-closed** hata döner. Her iki mod da tüm isimli başlatmalarda devralınan sağlayıcı kimlik bilgilerini ortamdan kaldırır. Hesap mutasyonu ve giriş işlemleri yalnızca insan-only kalır; ChatGPT cihaz girişi yerel bir etkileşimli terminal gerektirir.
   - **Provision & Modes:** `MainApprovalMode::AutoAll` `provision`'ı asla atlamaz; insan seçtiyse restart ve oturum kopmasında korunur (`/yolo main` süreli olduğu için restart'ta `Ask`'a düşer). İnsan tarafından etkinleştirilen `MainApprovalMode::FullAuto` (`full-auto`) bu kuralın açık istisnasıdır: `provision`, `update_request` ve `admin_tokens` dahil tüm Main Agent araçlarını ve Main Agent / Middle Manager kaynaklı worker onaylarını (scope istekleri dahil) otomatik onaylar; ancak restart sonrasında asla kalmaz (`Ask`'a düşer) ve yalnızca Admin seviyesindeki bir insan tarafından açılabilir: Telegram private Admin DM step-up onayı veya Admin bearer isteği `PUT /api/main/mode` ile tam olarak `confirm: "full-auto"`. `AdminAgent` G11 kuralı: onaylayanın seviyesi `required_level`'dan düşükse hiçbir onay çözülmez.
   - **Device Pairing (`worker --pair`):** Plaintext reddedilir (TLS zorunlu), Ed25519 PoP doğrulanır, `pair_code` asla audit/SSE'ye yazılmaz, onay `(pair_code, fingerprint)` çiftine constant-time bağlıdır.
3. **Prompt Injection & Skill Savunması:**
   - Tüm repo, medya, checkpoint, handoff ve skill içerikleri `<data ...>...</data>` veya `<untrusted_skill>` bloğunda verilir; `</data` kaçışı ASCII case-insensitive (`<\/data`) yapılır.
   - `is_checkpoint_entry` yalnızca `role == "system"` kabul eder (kullanıcı mesajı `[checkpoint]` ile sahte sıfırlama yapamaz).
   - Skill güveni yalnızca konumdan türetilir (`main:`/`project:`/`user:`/`repo:`); `O_NOFOLLOW`, `nlink==1`, SHA-256 doğrulama, değiştirilmiş `Repo`-tier skill reddi ve `.mini_harness/{,manager/}skills` için `bwrap --ro-bind` korunur.
4. **Telegram İzolasyonu:**
   - `MainAgentHub` asla `admin_events_tx`'e abone olmaz (`admin_events_receiver_count() == 0`).
   - `Notify` rolündeki sohbetler asla inline onay butonu almaz; yetkisiz kullanıcı/sohbetler sessizce reddedilir (`tg.denied` audit). Tek istisna: özel sohbette `/start` ve `/activate <token>` hız sınırlı yanıt alır. Yetkisiz kişilerin özel mesajları yine yanıtsız kalır, ancak Main Agent için güvenilmeyen veri olarak (redakte, sınırlı) saklanır.
   - Admin olmayan Telegram kullanıcısı Main Agent'a **asla** ulaşmaz; yalnızca kendi `confined` kişisel projesine (`u<user_id>`, `mini_harness/users/<user_id>/`) düşer. Hata durumunda Main'e geri düşme yoktur. `confined` tek yönlüdür ve ortak bilgi bankası bu projelere kapalıdır.
   - `mhu_*` kullanıcı token'ları tek kullanımlıktır, 24 saat geçerlidir, yalnızca SHA-256 özeti saklanır ve yalnızca `Viewer` rolü verir.
   - Middle Manager Telegram çıktısı yalnızca sunucu tarafından üretilen tek-projeli opak `OriginRef` üzerinden iletilir; model/worker asla `chat_id` görmez veya hedef seçemez, subagent'lar `telegram_reply` aracını asla devralmaz.

---

## 4. Öğrenilmiş Teknik İpuçları & Tuzaklar (Gotchas)

- Backend ve sandbox tuzakları (`CLAUDE_ACP_CMD` ETXTBSY, `codex-acp` çözümü ve `CODEX_HOME`, `bwrap` `$HOME`/`CARGO_HOME`, `agy acp` davranışı, Claude/OpenCode kota uçları, `cfg!(test)` izolasyonu): **[docs/agents/backend-tuzaklari.md](docs/agents/backend-tuzaklari.md)**.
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

Her yeni yetenek önce tekil kayıt tablosuna eklenir; yüzeyler buradan türetilir. Adım adım tarifler, gerekli testler ve dokümanlar: **[docs/agents/genisletme-tarifleri.md](docs/agents/genisletme-tarifleri.md)**.

| Tür | Kayıt | Tarif |
|---|---|---|
| Çalışma alanı aracı | `workspace_tools!` (`harness-core/src/tools/workspace.rs`) | [§1](docs/agents/genisletme-tarifleri.md#1-çalışma-alanı-aracı-workspace_tools) |
| Ajan aracı | `agent_tools!` (`harness-agent/src/tools/descriptor.rs`) | [§2](docs/agents/genisletme-tarifleri.md#2-ajan-aracı-agent_tools) |
| Sunucu operasyonu | `server_ops!` (`server/src/ops/catalog.rs`) | [§3](docs/agents/genisletme-tarifleri.md#3-sunucu-operasyonu-server_ops) |
| Backend | `register_backends!` (`harness-agent/src/backends/catalog.rs`) | [§4](docs/agents/genisletme-tarifleri.md#4-backend-register_backends) |
| Hesap ailesi | `register_account_families!` (`harness-agent/src/accounts/family.rs`) | [§5](docs/agents/genisletme-tarifleri.md#5-hesap-ailesi-register_account_families) |
| Ayar | `SETTINGS_DESCRIPTORS` (`harness-agent/src/settings/schema.rs`) | [§6](docs/agents/genisletme-tarifleri.md#6-ayar-settings_descriptors) |
| Main event türü | `main_events!` (`harness-wire/src/main_events.rs`) | [§7](docs/agents/genisletme-tarifleri.md#7-main-event-türü-main_events) |
| Wire DTO alanı | `harness-wire` | [§8](docs/agents/genisletme-tarifleri.md#8-wire-dto-alanı-harness-wire) |
| Prompt metni | kayıttan render (S7b) | [§9](docs/agents/genisletme-tarifleri.md#9-kayıttan-üretilen-prompt-metni-s7b) |
