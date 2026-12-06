# TODO

> Son güncelleme: 2026-12-06 (`feat/nvim-repl-ui`). Yalnızca açık işler tutulur; tamamlanan maddelerin ayrıntıları git geçmişindedir.

## Telegram Bot API (`crates/server`)

> Mimari plan: [`docs/telegram_api_plan.md`](docs/telegram_api_plan.md) (`agy/claude-opus-5-5` ile tasarlandı, mevcut `server`/`harness-core` arayüzleriyle doğrulandı).

- [ ] **Faz 1 — Outbound Bildirimler & İstemci:** `httpc::request_with_timeout` (+ URL/token sızdırmayan hata formatı), `BotToken` redaction, `telegram/{client,ratelimit,render,config,notify}.rs`, `FleetEvent` broadcast fan-out, `notify` rolündeki `chat_id`'ler, `POST /api/telegram/test`, `serve.toml` / CLI / `MINI_HARNESS_TELEGRAM_BOT_TOKEN` yapılandırması (`0600` token dosyası kontrolü).
- [ ] **Faz 2 — Inbound Long-Polling, Kimlik/RBAC & Onaylar:** `getUpdates` poller, `telegram_state.json` `update_id` kalıcılığı + `flock` tekillik kilidi (`409`/`429` yönetimi), yalnızca `Admin` ve `Notify` rolleri (`Notify` yalnızca outbound; yetkisiz hiçbir kullanıcı/sohbet hiçbir toola/komuta/ajana erişemez — sessiz ret + `tg.denied` audit; gruplarda `chat.id` + `from.id ∈ chat.users` zorunlu), salt-okunur komutlar (`/status`, `/workers`, `/tasks`, `/approvals`), `interact.rs` tek kullanımlık nonce'larla `apr_*` / `ap-*` / worker enrollment inline onay butonları ve Web UI yarış senkronizasyonu.
- [ ] **Faz 3 — İstek/Geri Dönüş (Request-Response) & Ajan Köprüsü:** Web UI'dan izole Telegram oturum havuzu (`admin_events_tx`'e kesinlikle abone olmadan, secret üreten tool'lar hariç), `/ask` + DM/mention yönlendirmesi, throttled `editMessageText` akışı + `typing`, `/cancel`, HTML 3900-karakter parçalama + `sendDocument`, `/run` ve `/exec` için 60 sn step-up onay butonları, programatik `TelegramHub::ask` ve `ask_human` MCP aracı.
- [ ] **Faz 4 — Web UI Yönetimi & Webhook Modu:** Admin Web panelinde Telegram kullanıcı/chat/olay yönetimi (`GET/PUT /api/telegram`), `internet` profili için opsiyonel `POST /telegram/webhook/<id>` (`X-Telegram-Bot-Api-Secret-Token` sabit zamanlı doğrulama), `--telegram-reset-webhook` ve metrikler.
- [ ] **Faz 5 — Sertleştirme & Doğrulama:** `types.rs` / `render.rs` fuzz testleri, localhost mock Telegram sunucusu ile 429/409/çökme-tekrarı testleri, token redaction & `admin_events_tx.receiver_count()` güvenlik testleri.

## Neovim UI & Bridge

- [ ] `wire_op` (`crates/client/src/nvim_bridge.rs`): `begin` op'unda aktif `model` gönderilsin; assistant başlığı `━━ Assistant · <model> · HH:MM ━━` görünsün (`chat.lua` `opts.model`'i zaten destekliyor).
- [ ] `nvim_bridge.rs`: `/settings <key> <val>` argümanları kalıcı olarak yazılsın (şu an argümanlar yok sayılıp yalnızca panel yenileniyor); Volt Dashboard Settings onay kutuları kalıcı olsun.
- [ ] Canlı etkileşimli doğrulama: `<Space>h` (`sessions/*`), `/compact`, `/subagent` ve native `session/load`.
- [ ] `crates/client/nvim/init.lua`: Chat penceresi (`mh_chat`) kapatıldığında aynı tab'daki prompt penceresi (`mh_prompt`) de kapansın; prompt penceresi kapatıldığında ise chat penceresi açık kalsın (mevcut `i/a/o` ile geri açma korunsun).
- [ ] **Neovim Admin TUI (Rust `AdminHttpClient` → `nvim-bridge` → Neovim panelleri):**
  - `crates/server/src/fleet/httpc.rs` istemcisini `harness-core`'a taşıyıp `--tls-ca` (custom CA) + `request_with_timeout` desteği ekle (Telegram Faz 1 ile ortak temel).
  - `crates/client` içinde Bearer token'lı `AdminHttpClient` (`--admin-url`, `MINI_HARNESS_ADMIN_TOKEN`; token asla Lua'ya veya `argv`'ye geçmez) oluştur.
  - `nvim_bridge.rs` üzerinden `WorkerControl` (`restart`/`shutdown`/`update`/enrollment `approve`/`reject`), sunucu genelindeki `/api/approvals`, sunucu `.cast` kayıtları, `/api/tokens`, `/api/connections` ve `/api/audit` görünümlerini mevcut Neovim panellerine + Volt Dashboard'a bağla.

## Admin Web Paneli & RMM

- [ ] Envanter tablosu görünümü (backend `GET /api/inventory` hazır).
- [ ] `GET /api/usage` toplam görünümü ve token bazlı hız sınırı.
- [ ] Tarayıcı bildirimi (webhook tarafı hazır).
- [ ] Step-up auth için TOTP 2FA.
- [ ] OIDC / SSO: gerçek bir IdP ile canlı doğrulama.

## Backend / Subagent

- [ ] Gerçek backend'lerle canlı doğrulama:
  - `native_compact` (`claude-agent-acp`)
  - süreç başına çoklu oturum
  - `session/fork` primer (cache isabeti de ölçülecek)
  - boşta uzak slot bırakma / lazy acquire (`connect`)
- [ ] `/role` komutu settings tarafında `opencode` backend'ini de desteklesin (`ROLE_BACKENDS` şu an yalnızca `agy`, `claude`).
- [ ] `subagent_broker`: `broker/progress` akışı ve Windows desteği.
