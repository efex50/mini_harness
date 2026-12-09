# TODO

> Son güncelleme: 2026-12-09 (`main`). Tüm sıradaki işler tamamlandı ve doğrulandı (`cargo fmt/check`, birim/entegrasyon testleri, `bun run build`, Neovim headless Lua testleri ve Opus güvenlik denetimi).
> **Tamamlanan ana fazlar (arşivden düşüldü):** Orchestrator Faz 1–7 (ScopeSet, Subagent Escalation, Worker→Server→Human Escalation, MainAgent, ProvisionBroker, Projects/Middle Manager, İzole Skill Sistemi Faz 5b, Workflow Core + Design Loop Faz 6/6b), Telegram Bot API Faz 1–7 (`ToolGroup::Telegram`, medya deposu, `agy` izole geçici dizin ses transkripti, `/mode` + `MainApprovalMode`, event-driven handoff completion trigger, `schedule`), Neovim Admin TUI, Web Envanter/Usage/TOTP 2FA, 1. Dalga Godfile bölmesi (`server.rs`, `nvim_bridge.rs`, `worker.rs`, `api.rs`, `repl.rs`), `architecture.md` güncellemesi ve `mini_harness -h agent`.

---

## Sıradaki İşler

- [x] **Hesap Önceliği (`priority`) ve Canlı Kota Bazlı Seçim (`highest_quota`):**
  - **Bağlam:** Şu an `AccountStrategy::Failover` ([crates/harness-agent/src/accounts/router.rs](crates/harness-agent/src/accounts/router.rs)) hesapları `registry.json` (`BTreeMap`) alfabetik sırasına göre seçiyor; `least_loaded` ve `round_robin` ise canlı kota yüzdesine değil yerel yüke bakıyor.
  - **Yapılacak:**
    1. `Account` içine `#[serde(default = "default_priority")] pub priority: i32` (küçük sayı = yüksek öncelik, varsayılan `100`) + CLI `mini_harness account priority <name> <n>` + Telegram `/accounts priority <name> <n>` ekleyerek `failover` sırasını isimden bağımsız kontrol etmek (ör. A kotası bitmeden B'ye geçilmemesi).
    2. `AccountStrategy::HighestQuota` stratejisi: `QuotaBucket` verisini (Claude OAuth 5h/7d + AGY `agy usage` 5h/7d, kısa TTL önbellekli) okuyarak yeni oturumlar için kalan kotası en yüksek sağlıklı hesabı seçmek (sticky session korunarak).

- [x] **UI Güncellemesi (Web & Neovim) — Kota Göstergeleri, Yeni Özellikler & Menü Ağacı:**
  - **Bağlam:** Son eklenen özellikler (Çoklu Hesap Profilleri, canlı Claude/AGY/DeepSeek kota göstergeleri, `worker --pair` bekleyen eşleştirme onayları, `MainApprovalMode`, `schedule` zamanlayıcıları, `compact_stale_ttl_secs`, `default-backend auto`) şu an CLI/Telegram/HTTP API'de var ama Web UI (`web/src/`) ve Neovim UI (`crates/client/nvim/`) ekranlarına henüz yansıtılmadı.
  - **Yapılacak:**
    1. **Canlı Kota Göstergeleri:** Web UI ve Neovim status/dashboard ekranlarına hesap bazlı kalan 5h/7d kota barları + reset süresi + DeepSeek bakiyesi (`/api/usage` içindeki `accounts` verisiyle).
    2. **Menü Ağacı (Navigation / Config Tree):** Web Admin sidebar + Neovim Volt Dashboard için hiyerarşik menü ağacı (Fleet & Pairing, Main Agent & Schedules, Projects & Modes, Accounts & Quotas, Security & Skills, Settings) — tüm yapılandırma ve özelliklere tek yerden kolay erişim.

- [x] **Auto-Compact İyileştirmesi (Stale / İnaktiflik TTL + Backend-Bağımsız Compact):**
  - **Bağlam:** Şu an Middle Manager (`crates/worker/src/fleet/worker/fleet_task.rs`, `compact_oversized_resume`: `>40` kayıt / `>48K` karakter) yalnızca `claude`/`claude-adapter` için `/compact` gönderiyor; `MainAgentHub` (`crates/server/src/main_agent/mod.rs`, `maybe_compact`: `>30` turn / `>40K` karakter) ise sadece uzunluğa bakıyor. İkisinde de zaman/inaktiflik kontrolü yok.
  - **Yapılacak:**
    1. Yapılandırılabilir inaktiflik eşiği (örn. 24–48 saat): oturumdaki son kaydın üstünden X saat geçtiyse (prompt cache zaten bayatlamıştır) otomatik sıkıştırma veya özetli taze oturuma geçiş.
    2. Backend-bağımsız Middle Manager compact: `agy`/`opencode` backend'lerinde de eşik aşılınca veya oturum bayatlayınca kısa checkpoint/özet üretip yeni `session_id` ile devam etme.

- [x] **Çoklu Hesap Profilleri (`claude@acc` / `agy@acc`), Yönetim, Usage & Kota Failover:**
  - **Bağlam:** Şu an `claude` ve `agy` tek varsayılan hesapla çalışıyor (`crates/harness-agent/src/settings.rs` içindeki `custom_backends` yalnızca `cmd`/`args` tutuyor). LXC yerine hafif process-bazlı izolasyon hedeflenir.
  - **İsimlendirme, Etiketler & İzolasyon:** Her hesabın benzersiz bir `name`'i (örn. `claude-work`, `agy-backup`) ve opsiyonel `tags`'leri (`paid`, `fast-only`, `backup`) olur. Kimlik verileri `<data>/accounts/<name>/` (`0700`) altında tutulur; `claude` için `CLAUDE_CONFIG_DIR` veya `bwrap --bind <hesap_dizini> ~/.claude`, `agy` için Linux `bwrap --bind <hesap_dizini> ~/.gemini` ile yalnızca kimlik dizini soyutlanır (gerçek `$HOME` ve `cwd` bozulmaz, sıfır container/ek RAM yükü).
  - **Hesap Ekleme & Yönetim (CLI, Telegram, Web — yalnızca insan):**
    - CLI: `mini_harness account add <name> --backend claude|agy [--tag ...]`, `list`, `check`, `usage`, `enable|disable`, `tag`, `remove` (`bwrap` içinde doğrudan `claude auth login` / `agy` OAuth akışını başlatır).
    - Telegram Admin (`/accounts`): `/accounts` (liste + durum), `/accounts add <name> <claude|agy> [tags...]` (arka planda `bwrap` login başlatır, yakalanan OAuth linkini Telegram'a atar ve gerekirse kodu reply ile stdin'e iletir), `/accounts enable|disable|tag|check|usage|remove`.
    - Güvenlik: Hesap oluşturma/login/silme/enable-disable yalnızca insan (Telegram Admin, Web Admin + step-up veya CLI) tarafından yapılabilir; LLM / `MainAgent` asla hesap değiştiremez veya credential dizinine erişemez (yalnızca salt-okunur `name`/`backend`/`tags`/`healthy|cooldown` özeti görür).
  - **Hesap Bazlı Usage & Kota Takibi:**
    - `agy`: İlgili hesabın `bwrap` izolasyonunda doğrudan `agy usage` çalıştırılıp gerçek kota/reset bilgisi okunur.
    - `claude`: Yerleşik CLI usage komutu olmadığından her ACP turunun `TokenUsage` + `cost_usd` verisi `account_name` bazında 5-saatlik kayan pencere + günlük/haftalık sayaç olarak kaydedilir (`GET /api/usage` + `/accounts usage`); ayrıca `429`/kota hatalarından dönen reset zamanı parse edilip `cooldown_until` olarak işlenir.
  - **Havuz, Paralel Kullanım & Failover:** ACP `PoolKey`'e `account: Option<String>` eklenir (hesaplar ayrı ACP süreçlerinde kendi `session_cap = 5` kotası ve preset yetenekleriyle çalışır). Strateji config'den seçilebilir (`strategy = "failover" | "least_loaded" | "round_robin"`): aynı `session_id` her zaman aynı hesaba yapışır (**sticky session** — prompt cache bozulmaz), farklı oturumlar/projeler/paralel subagent'lar hesaplar arasında paralel dağıtılır; `FailureKind::Quota` veya `429` alan hesap geçici cooldown'a alınıp trafik otomatik sağlıklı hesaplara kaydırılır.

- [x] **Dinamik Rol & Backend Oto-Seçici (`fast` / `coder` / `designer`):**
  - **Bağlam:** Şu an `crates/harness-agent/src/settings.rs` (`default_role_model`) ve `tools/roles.rs` her rol için sabit tek bir `(backend, model, reasoning)` döndürüyor; bir model kaldırıldığında (örn. `gemini-3.8-flash`) veya bir backend'in hesap kotası dolduğunda elle ayar değiştirmek gerekiyor.
  - **Hesap & Kota Bazlı Otomatik Backend Seçimi:** Rol çağrıldığında (`fast`, `coder`, `designer`) yalnızca tek bir varsayılan backend'e bağlı kalmak yerine, aktif/sağlıklı hesap havuzuna (kurulu backend'ler + cooldown/kota durumu + mevcut yük) göre en uygun `(backend, account)` çiftini otomatik seçer; örn. `claude` hesapları kotadaysa otomatik sağlıklı `agy` veya `opencode` hesabına geçer.
  - **Canlı Katalog Model Eşleştirme:** Seçilen backend'in ACP `models` listesinden o rol için mevcut en uygun `(model, reasoning)` çiftini öncelikli aday/aile kuralıyla seçer (operatörün `settings.json` override'ı her zaman önceliklidir; ilk aday kaldırıldıysa bir sonraki mevcut modele otomatik düşer).

- [x] **Faz 4d — Eşleştirme Kodu (`worker --pair`):**
  - **Bağlam:** Şu an yeni worker kurulumu `ProvisionBroker` üzerinden aktivasyon token'ı claim ederek yapılıyor (`crates/server/src/provision.rs`).
  - **Yapılacak:** Telegram'dan tamamen sırsız kurulum için device-code tarzı `worker --pair` kaydı (kısa kod + host-key parmak izi onayı, kimlik bilgisinin doğrudan worker TLS hattından iletilmesi).

- [x] **Opus Güvenlik Sertleştirme Notları (Orta / Düşük — bloklayıcı değil):**
  - `crates/server/src/main_agent/workflow.rs`: `data_block` kaçışını büyük/küçük harf duyarsız yap; `PromptMain` (`Adopted`) için idle bekleme ekle ve `adopt()` takip handoff'una ebeveyn `reply_chat_id` değerini aktar.
  - `crates/server/src/main_agent/mod.rs`: `MainApprovalMode::AutoAll` için opsiyonel TTL veya restart sonrası `Ask`'a sıfırlama.
  - `crates/server/src/telegram/media.rs`: `unsupported_note` içinde `mime` alanını `[A-Za-z0-9/+.-]` ve uzunluk tavanıyla sanitize et.
  - `crates/server/src/main_agent/schedule.rs`: zamanlayıcı tetiklendiğinde oluşturan token'ın iptal edilip edilmediğini yeniden doğrula ve `schedule.cancel` için sahiplik kontrolü ekle.
  - `crates/harness-core/src/tools/shell.rs` & `crates/harness-agent/src/skills/discover.rs`: `--ro-bind` öncesi `.mini_harness/{,manager/}skills` dizinlerini ön-oluştur; `changed_since_index == true` iken `Repo`-tier `skill_read` reddet.

- [x] **2. Dalga Godfile Bölmesi (Opsiyonel):**
  - **Bağlam:** 1. dalga (5 dev dosya, ~40.4K satır → 3.9K kök) tamamlandı. Kalan 2.000–3.500 satırlık adaylar: `crates/workflow-core/src/design_loop.rs` (3.547), `crates/harness-agent/src/tools/subagent.rs` (3.470), `crates/server/src/admin/agent.rs` (2.975), `crates/server/src/fleet/tokens.rs` (2.847), `crates/harness-agent/src/tools/subagent_broker.rs` (2.660), `crates/harness-agent/src/fleet/ctl.rs` (2.565).

---

## Canlı Doğrulama (Otomatik testler yeşil, manuel smoke test kalanlar)

- [ ] **OIDC / SSO:** Gerçek bir dış IdP ile canlı doğrulama *(localhost HTTPS mock IdP E2E testi geçiyor)*.
- [ ] **Gerçek Backend'ler:**
  - `native_compact` (`claude-agent-acp`)
  - `session/fork` primer (cache isabet oranı ölçümü)
  - Boşta uzak slot bırakma / lazy acquire (`connect`)
  *(Not: Neovim etkileşimli terminal smoke testi `<Space>h`, `session/load`, `/compact`, `/subagent` `--debug-cinema` + PTY ile doğrulandı; süreç başına çoklu oturum `agy acp` ile canlı doğrulandı ve `session_cap = 5` yapıldı.)*

---

## Gelecek Fikirler (Kullanıcı Onayı Olmadan Başlanmayacak)

> **⚠️ ÖNEMLİ NOT:** Aşağıdaki maddeler yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça istemeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

- [ ] **Telegram Direkt Middle Manager Kanalı (Opsiyonel):**
  - Varsayılan akış `MainAgent` kalmak üzere, sık çalışılan projeler için **Telegram Forum Topic ↔ Proje eşlemesi** (her topic = 1 proje Middle Manager'ı, `General` = `MainAgent`) veya kısa `/p <proje> <mesaj>` yönlendirmesi.
  - Proje bazlı oturum kilidi/kuyruğu (aktif handoff ile çakışmayı önlemek için) ve direct tur sonrası kısa özetin proje durumuna kaydedilmesi (`MainAgent` bağlam kopukluğunu önlemek için).

- [ ] **MainAgent Bilgi Bankası & İndeksli Proje Wiki / Arama Motoru *(ONAYSIZ BAŞLAMA)*:**
  - **Amaç:** Middle Manager'ların proje mimarisini, çalışma şeklini ve tarih/sürüm (`git_sha`) bazlı değişiklik özetlerini kalıcı bilgi deposuna kaydetmesi; `MainAgent`'ın Middle Manager'ı uyandırmadan bu depodan anında cevap verebilmesi ve auto-compact sırasında bağlam/karar kaybının en aza indirilmesi.
  - **İndeksli Wiki & Parçalama:** Tek dev dosya yerine proje başına hiyerarşik/indeksli wiki yapısı (ana özet + konu linkleri içeren küçük bir `index` sayfası ve boyut sınırına göre parçalara bölünmüş alt konu/sürüm sayfaları; mevcut `architecture.md` + `crates/*/architecture.md` dosyaları doğrudan birincil kaynak olarak taranabilir). `MainAgent` önce indeksi veya arama sonuçlarını görüp yalnızca ilgili parçayı (`knowledge_get`) okur.
  - **Hibrit Arama:** Varsayılan olarak sıfır ekstra servis/RAM gerektiren **SQLite FTS5 (BM25)** + metadata filtreleri (`project_id`, `date`, `git_sha`, `kind`); opsiyonel ikinci katman olarak yerel/harici embedding modeli ile vektörel arama (RRF birleştirme; embedding kapalıyken FTS5 tek başına çalışır).
  - **Besleme & Güvenlik:** Biten `handoff` raporlarının otomatik tarihli indekslenmesi + Middle Manager'lar için parça-parça doküman yayınlama aracı; indeksleme öncesi zorunlu `redact_secrets`, boyut kotaları ve `MainAgent`'a dönerken `<data>` çerçevelemesi.

- [ ] **Büke (`efeengine/crates/buke`) + `efevm` Dinamik Komut / Mod Sistemi *(ONAYSIZ BAŞLAMA)*:**
  - **Amaç:** Sunucuyu yeniden derlemeden / restart etmeden yeni Telegram `/komut` ve olay-tabanlı (`@command`, `@event`) otomasyonlar ekleyebilen, kendi kendini evrimleştirebilen güvenli eklenti mimarisi.
  - **Kaynak:** `/home/efe/remote-builds/efeengine/crates/{buke,efevm,efemod}` (`efevm` tek bağımlılık `crc32fast`, saf Rust, ham pointer / FS / ağ / `env` erişimi yok, yakıt + bellek kotalı).
  - **Güvenlik Sınırları:** Yalnızca `crates/server` tarafında çalışır (`worker-lite` tamamen izole); `.buke` modülleri `<data>/main_agent/mods/` altında yalnızca insan onayı + SHA-256 sabitleme ile aktif olur; yalnızca açıkça bağlanan `harness.*` host API'lerini çağırabilir (sunucu sırlarına/dosyalarına fiziksel erişim imkânsız); yerleşik çekirdek komutlar (`/status`, `/approvals`, `/cancel`, `/mode`) ezilemez.
  - **Otomatik Menü:** Onaylanan `@command` modülleri derlenip belleğe alındığında Telegram'a otomatik `setMyCommands` senkronu yapılır.

- [ ] **İsteğe Bağlı Küçük Takip İşleri (Düşük Öncelik):**
  - Skill UI kısayolları: Web `SkillsView.vue`, REPL/nvim `/skills` ve `serve skills` CLI alt komutları *(HTTP API `GET/PUT/DELETE /api/main/skills` ve `/api/projects/:id/skills` aktif)*.
  - Google Drive köprüsü (`ToolGroup::Drive`): tek `folder_id` kilitli yükleme/okuma, `redact_secrets`, herkese açık link için zorunlu insan onayı.
