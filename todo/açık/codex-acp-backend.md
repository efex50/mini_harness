# Codex / ChatGPT Backend'i (`codex-acp` → `codex app-server` → `codex exec` geri düşüşü) + `chatgpt` Hesap Ailesi

- **Durum:** açık
- **Tarih:** 2026-12-13 (araştırma güncellemesi aynı gün)

## Bağlam

Bugünkü backend'ler: `claude` (`claude-agent-acp`), `agy` (`agy acp`), `opencode` — `crates/harness-agent/src/backends/{claude,gemini,opencode}.rs`, `BackendPreset` (`backends/mod.rs`). Hesap aileleri yalnızca `AccountBackend::{Claude, Agy}` (`accounts/mod.rs:66`); `OpenCode` ve `Custom` hesap desteğinden muaf.

Kullanıcı isteği (2026-12-13):
1. OpenAI **Codex** ajanı backend olarak eklensin; kullanıcının **ChatGPT Plus** üyeliği kullanılacak.
2. `mini_harness account` CLI'da **`chatgpt`** hesap ailesi olsun (`account add <ad> --backend chatgpt`).
3. Codex ACP köprüsü olmazsa **CLI olarak** yine Codex'e düşülsün.

## İlerleme

- [x] **Dilim 1 (2026-12-13):** `--backend codex` (alias `codex-acp`) — `backends/codex.rs`, komut çözümü (`--cmd` → `CODEX_ACP_CMD` → PATH `codex-acp` → `~/.local/bin/codex-acp`), çevrimdışı katalog, `reasoning_effort` config option, izin → Codex modu (`read-only` / auto-all'da `workspace-write`; `agent*` asla), rol varsayılanları (coder/advisor `gpt-6.3-astra` medium; otomatik sırada en son), yardım/şema. Kodlayan: `gpt-6.3-astra` (medium) coder ajanı.
- [x] Düzeltme: codex-acp `session/request_permission` yalnız `toolCallId` gönderiyor → önceki `tool_call` güncellemesinden başlık/girdi önbelleği; `rawInput = {server, tool, arguments}` biçimi tanınıyor. Canlı: auto-read okuma ✓, auto-read yazma reddi ✓, auto-all yazma ✓, `--role coder --backend codex` ✓.
- [x] Dilim 2 (2026-12-13): `chatgpt` hesap ailesi (`CODEX_HOME=<home>/codex`, `codex login --device-auth`, `codex login status`), `codex app-server` kota istemcisi (`5h`/`7d`), sağlık + Telegram etiketleri. Tasarım: Astra (`docs/research/chatgpt-hesap-ve-dotfiles-izolasyon-tasarimi.md`); kod: `--role coder` ajanları. Canlı hesapla doğrulama insan girişini bekliyor.
- [x] Dilim 3 (2026-12-14):
  - Telegram `chatgpt`/`codex` eşlemesi;
  - Neovim seçicileri ve `CX` rozeti;
  - web `GPT` rozeti ve Main Agent backend listesi;
  - dokümanlar (`970cefe`).
- [x] Yerel araç kısıtlaması doğrulaması (2026-12-14): Codex'in yerel shell'inin tüm diski okuyabildiği bulundu (`bug/007`).
  - Düzeltme `b2dd852`: zorunlu bwrap sandbox'ı.
  - Kalan risk: seçili profil görünür kalıyor.
- [x] Dinamik rol sıralaması (`29d6e5b`): codex adayları kotaya göre öne geçiyor.

## Araştırma Özeti (web, 2026-12-13 — canlı doğrulanmadı)

- **Doğrudan token yok:** Plus bir API anahtarı değildir (OpenAI API ayrı ücretli). ChatGPT OAuth token'ını çıkarıp `chatgpt.com/backend-api/...` uçlarına kendi kodumuzla gitmek resmi değil, ToS/hesap riski → **yapılmayacak**. Yalnız resmi Codex istemcileri (CLI / app-server / codex-acp) kullanılır.
- **Kimlik:** `codex login` (tarayıcı) veya **`codex login --device-auth`** (sunucu/SSH için uygun). Dosya tabanlı depoda kimlik `$CODEX_HOME/auth.json` (varsayılan `~/.codex`); alternatif OS keyring → bizde **dosya modu zorlanmalı** (`cli_auth_credentials_store = "file"` — anahtar adı doğrulanacak). `codex login status` giriş durumunu gösterir. `auth.json` parola gibi korunmalı; Codex onu kendisi tazeler.
- **`codex-acp`:** Zed'in köprüsü artık `agentclientprotocol/codex-acp` altında (1.1.x). Kimlik: ChatGPT aboneliği, `CODEX_API_KEY` veya `OPENAI_API_KEY`. Bir istemci logunda `agentCapabilities.loadSession = true` görülmüş; kalıcı oturum hakkında açık bir issue var (#336) → `session/load` / `session/resume` davranışı canlı test edilmeli. ACP spec'inde `session/resume` 2026-04-22'de stabil oldu.
- **`codex app-server`:** OpenAI'ın **resmi ve desteklenen** entegrasyon sınırı. stdio JSON-RPC (`codex app-server`, deneysel `--listen ws://127.0.0.1:…`). Akış: `thread/start` → `turn/start` → akış bildirimleri; onaylar sunucudan istemciye istek olarak gelir (ör. `item/commandExecution/requestApproval`). Şema: `codex app-server generate-json-schema`.
- **Kota (Plus 5 saatlik / haftalık):** app-server'da **`account/rateLimits/read`** (openai/codex PR #5302) → mevcut `usage.rs` pencere modeline (5h/7d yüzdesi + reset) doğrudan oturur. Topluluk raporu: panel kota gösterirken istek limit hatası alınabiliyor → in-band hata yine soğuma tetiklemeli.
- **`codex exec --json`:** etkileşimsiz/CI giriş noktası; JSONL olay akışı; `CODEX_HOME` ile hesap seçimi; `codex exec resume` ile devam.
- **MCP:** Codex MCP sunucularını `config.toml` `[mcp_servers.<ad>]` tablosundan okur (ACP'de `session/new mcpServers` ile de verilebilir) → harness araçları + `subagent` köprüsü enjekte edilebilir.
- **opencode yolu (hızlı deneme):** opencode ChatGPT Plus/Pro girişini yerel olarak destekliyor (ikincil kaynak: v1.1.11+). Kurulu sürüm 1.19.4; şu an yalnız Google + DeepSeek kimliği var. Kimlik tek `~/.local/share/opencode/auth.json` → hesap başına izolasyon için `XDG_DATA_HOME=<account_home>` gerekir. Üçüncü parti `opencode-openai-codex-auth` vb. eklentiler **kullanılmayacak** (kimliğe dokunan tedarik zinciri riski).

## Tasarım

### 1. Hesap ailesi: `AccountBackend::Chatgpt` (`label = "chatgpt"`)

- `mini_harness account add efe-gpt --backend chatgpt [--tag …]` → `<data>/accounts/efe-gpt/` (0700) içinde `CODEX_HOME=<account_home>/codex`.
- Login (**yalnızca insan**, mevcut `account login` akışı): `CODEX_HOME=… codex login --device-auth` (headless); `account_cli::check()` yoklamasıyla giriş tamamlanınca biter.
- `isolation::check` → `CODEX_HOME=… codex login status` (ucuz, sıfır token) → `account check`, saatlik `account_health` monitörü ve Telegram logout uyarıları otomatik kapsar.
- Usage → `codex app-server` + `account/rateLimits/read` (kısa ömürlü süreç, 20 sn zaman aşımı) → 5h/7d `UsageWindow`; `cache_robin` / `highest_quota` / `priority` aynen çalışır. 401 → `login status` + tek tekrar (Claude akışıyla aynı).
- Spawn izolasyonu: `env_remove` → `OPENAI_API_KEY`, `CODEX_API_KEY`, `OPENAI_BASE_URL`, `OPENAI_ORG_ID`/`OPENAI_PROJECT` (+ mevcut Anthropic/Google listesi); `<data>/accounts` hard-deny ve `bwrap --tmpfs` maskesi değişmez; `codex` hesaplarında `bwrap` yoksa **fail-closed** (agy ile aynı).
- `from_preset`: `BackendPreset::Codex → Some(Chatgpt)`; ileride opencode-OpenAI modelleri de bu aileye bağlanabilir (hesap başına `XDG_DATA_HOME` ile).

### 2. Backend: `BackendPreset::Codex` — geri düşüş merdiveni

| Kademe | Taşıma | Kullanım | Not |
|---|---|---|---|
| **A** | `codex-acp` (ACP) | Tüm roller, mevcut ACP havuzu | Komut: `CODEX_ACP_CMD` env'i (ör. `npx @zed-industries/codex-acp` / yeni paket adı — doğrula); en az kod |
| **B** | `codex app-server` (JSON-RPC) | A çalışmazsa / eksikse (load, onay, model seçimi) | Resmi sınır; `thread/turn/item` olaylarını iç `SessionUpdate` akışına çeviren ince adaptör; onay istekleri mevcut onay kuyruğuna |
| **C** | `codex exec --json` | Son çare; `fast`/oneshot ve tek-tur işler | JSONL → metin/araç olayları; devam `codex exec resume`; etkileşimli onay yok → yalnız `auto-read`/`auto-all` modlarında |

- Seçim: `settings.json` `codex.transport = "auto" | "acp" | "app-server" | "exec"`; `auto` = `initialize` başarısız ya da gerekli yetenek yoksa bir alt kademeye düş, audit'e `backend.codex.fallback` yaz.
- Model/effort: katalogdan (`catalog_models_for`); ACP'de `session/set_model`, app-server'da `thread/start` parametreleri, exec'te `-m` / `-c model_reasoning_effort=…`.
- Sandbox: Codex'in kendi sandbox'ı + bizim `bwrap` iç içe sorun çıkarabilir → Codex'te `sandbox_mode` harness politikasına göre ayarlanmalı (doğrula); yazma izinleri yine harness'ın permission modundan türetilir.

### 3. Roller ve yüzeyler

- Rol kataloğu: `fast` / `coder` / `designer` için Codex model eşlemesi (`tools/roles.rs`, `role_catalog.rs`); `todo/açık/coder-agy-sonnet-ve-backend-failover-sirasi.md` sıralı aday listesine `codex:<model>` adayı.
- Yüzeyler: CLI `--backend codex`, `subagent(backend="codex")` şeması, Neovim/Web ayar + envanter + usage ekranları, `remote.rs` / worker `managed.rs` backend listeleri, `mini_harness -h agent`.

## Yapılacaklar / Doğrulama

- [ ] İnsan: `npm i -g @openai/codex` (+ `codex-acp`) kurulumu onayı; Plus hesabıyla `mini_harness account add <ad> --backend chatgpt` → device-auth girişi.
- [ ] Canlı keşif (kod öncesi): `codex --version`, `codex login status` çıktı biçimi, `codex app-server generate-json-schema` → `account/rateLimits/read` yanıt alanları, `codex-acp` `initialize` yetenekleri (`loadSession`, `sessionCapabilities.resume`, görsel girdi), dosya-modu kimlik anahtarı.
- [ ] `AccountBackend::Chatgpt` + `account_cli` (add/login/check/usage) + `usage.rs` rate-limit okuyucu + `isolation` env temizliği + testler (`cfg!(test)` ile host erişimi kapalı).
- [ ] Kademe A: `BackendPreset::Codex` + `backends/codex.rs` + mock ACP testleri + canlı smoke (prompt, araç çağrısı, MCP araçları, `session/load`, subagent, hesap seçimi).
- [ ] Kademe B/C: yalnız A'da eksik çıkan yetenekler için; önce app-server adaptörü, sonra exec.
- [ ] (İsteğe bağlı hızlı deneme) opencode ile ChatGPT girişi + `openai/*` modelleri; hesap başına `XDG_DATA_HOME` izolasyonu araştırması.
- [ ] Dokümanlar: `crates/harness-agent/architecture.md`, `AGENTS.md` gotchas (Codex kimliği, `CODEX_HOME`, geri düşüş merdiveni).

## Kaynaklar

- OpenAI Codex Authentication: https://developers.openai.com/codex/auth
- OpenAI Codex Non-interactive mode: https://developers.openai.com/codex/noninteractive
- OpenAI Codex App Server: https://developers.openai.com/codex/app-server
- OpenAI Codex MCP: https://developers.openai.com/codex/mcp
- app-server `account/rateLimits/read`: https://github.com/openai/codex/pull/5302
- codex-acp issue #336: https://github.com/agentclientprotocol/codex-acp/issues/336
- ACP session resume RFD: https://agentclientprotocol.com/rfds/session-resume
- Zed — ChatGPT aboneliği: https://zed.dev/blog/chatgpt-subscription-in-zed
- opencode Codex OAuth (ikincil): https://blog.devgenius.io/jump-ship-in-minutes-codex-oauth-now-works-in-opencode-d2708c32f571
