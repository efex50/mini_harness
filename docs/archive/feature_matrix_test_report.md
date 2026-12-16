> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# `mini_harness` Kapsamlı Özellik Envanteri ve Canlı QA Test Raporu

- **Test Tarihi:** 2026-12-08 (yerel sistem saati; `efeserver` üzerinde canlı)
- **Hedef Sistem:** `mini_harness` v0.1.0 (`/home/efe/.local/bin/mini_harness`, `mini-harness-serve.service`, `mini-harness-worker.service`)
- **Çalışma Alanı:** `/home/efe/projeler/mini_harness`
- **Güvenlik Notu:** Testler sırasında `.env` veya `/home/efe/.config/mini_harness/server/*.token` içerikleri hiçbir çıktıya yazdırılmamıştır; çalışan servisler durdurulmamış/değiştirilmemiş ve `/tmp` altında oluşturulan tüm geçici dizinler temizlenmiştir.

## Özet Sayımlar

| Durum | Adet |
| --- | ---: |
| **PASS** | 51 |
| **FAIL** | 1 |
| **PARTIAL** | 2 |
| **MANUAL** | 9 |
| **Toplam** | **63** |

---

## Tespit Edilen Hatalar / Eksikler

1. **[FAIL] `mini_harness fleet ls` (ve `println!` kullanan CLI çıktıları) borulandığında (SIGPIPE) panikliyor (`#11`)**
   - **Yeniden Üretme (Reproduction):**
     ```bash
     MINI_HARNESS_CTL_TOKEN="$(tr -d '\r\n' < /home/efe/.config/mini_harness/server/ctl.token)" \
       /home/efe/.local/bin/mini_harness fleet --server 127.0.0.1:7878 --tls \
       --tls-ca /home/efe/.config/mini_harness/server/server.crt --tls-server-name efeserver \
       ls efeserver-efeserver-fed0ce | head -n 20
     ```
   - **Gözlenen Çıktı:** İlk 20 satır yazıldıktan sonra `head` `stdout` borusunu kapattığında süreç `thread 'main' panicked at library/std/src/io/stdio.rs:1165:9: failed printing to stdout: Broken pipe (os error 32)` hatasıyla panikledi. (Borusuz `fleet ls --json` 91 girdi döndürerek exit 0 ile tamamlandı.)

2. **[PARTIAL] `mini_harness ui --help` kendi `ui` yardımını değil `nvim-bridge` yardımını basıyor (`#12`)**
   - **Yeniden Üretme (Reproduction):**
     ```bash
     /home/efe/.local/bin/mini_harness ui --help
     /home/efe/.local/bin/mini_harness help ui
     ```
   - **Gözlenen Çıktı:** `src/main.rs` içinde `Commands::Ui` `disable_help_flag = true` ile tüm argümanları doğrudan `nvim_launcher::run_ui(&args)` -> `BridgeArgs` ayrıştırıcısına ilettiği için `mini_harness ui --help` çıktısında `Usage: nvim-bridge [OPTIONS]` başlığı görünüyor ve `[-- nvim args]` sözdizimi gösterilmiyor (`mini_harness help ui` ise `Open the isolated Neovim UI: ui [bridge options] [-- nvim args]` metnini gösteriyor).

3. **[PARTIAL] `worker-lite` release binary derlenmemiş / kurulu değil (`#47`)**
   - **Yeniden Üretme (Reproduction):**
     ```bash
     ls -la /home/efe/projeler/mini_harness/target/release/worker-lite /home/efe/.local/bin/worker-lite
     ```
   - **Gözlenen Çıktı:** `target/debug/worker-lite` mevcut ve çalışıyor (`worker-lite 0.1.0`), ancak `target/release/worker-lite` ve `/home/efe/.local/bin/worker-lite` mevcut değil.

---

## Tam Özellik Envanteri ve Test Matrisi

| # | Kategori | Özellik | Test Yöntemi | Durum (PASS/FAIL/PARTIAL/MANUAL) | Kanıt / Notlar |
| ---: | --- | --- | --- | --- | --- |
| 1 | CLI (`mini_harness`) | Sürüm ve ana yardım (`--version`, `--help`) | `/home/efe/.local/bin/mini_harness --version` ve `--help` | PASS | `mini_harness 0.1.0`; tüm ana bayraklar (`--backend`, `--model`, `--reasoning`, `--toolset`, `--tools`, `--output-filter`, `--rtk`, `-r`, `-c`) ve alt komutlar listelendi (exit 0). |
| 2 | CLI (`mini_harness`) | `serve` ve `serve init` alt komutları (`--help`) | `mini_harness serve --help`, `mini_harness serve init --help` | PASS | Profiller (`dev`, `lan`, `internet`), `--tls-cert/--tls-key`, `--admin-listen`, `--proxy-cidr`, Telegram/MainAgent/RMM bayrakları doğrulandı (exit 0). |
| 3 | CLI (`mini_harness`) | `connect`, `main`, `design`, `advise` yardımları | `mini_harness <subcmd> --help` | PASS | 4 alt komutun da CLI şeması ve seçenekleri hatasız yazdırıldı (exit 0). |
| 4 | CLI (`mini_harness`) | `history` alt komutu (`--help` & canlı) | `mini_harness history --limit 5` | PASS | Kayıtlı yerel oturumlar (`20c78f4b...`, `15d970ad...`, `e937540a...`) tablo halinde listelendi (exit 0). |
| 5 | CLI (`mini_harness`) | `settings` alt komutu (`--help` & `show`) | `mini_harness settings show` | PASS | `/home/efe/.config/mini_harness/settings.json` okundu; roller (`coder`, `designer`, `fast` × `agy/claude/opencode`), havuz ve replay limitleri gösterildi (exit 0). |
| 6 | CLI (`mini_harness`) | `tool ls/read/search/edit/shell` ve `WorkspaceGuard` | `tool ls`, `tool read Cargo.toml`, `tool search WorkflowRegistry`, `/tmp` içi `tool edit`, `tool shell -- echo qa_shell_ok`, `tool read /etc/passwd` | PASS | `ls/read/search/edit` çalıştı; `tool shell` `sandbox=bwrap (net=off)` ile `qa_shell_ok` döndürdü; `/etc/passwd` `Error: path escapes workspace root` (exit 1) ile engellendi. |
| 7 | CLI (`mini_harness`) | `mcp-serve` JSON-RPC stdio sunucusu | `printf '{"method":"initialize"...}\n{"method":"tools/list"...}\n' \| mini_harness mcp-serve --root . --tools read-only` | PASS | `initialize` (`serverInfo: mini-harness 0.1.0`) ve filtrelenmiş `tools/list` (`ls`, `read`, `search`) geçerli JSON-RPC yanıtı döndürdü. |
| 8 | CLI (`mini_harness`) | `mcp-proxy` ve gizli `admin-mcp` yardımları | `mini_harness mcp-proxy --help`, `mini_harness admin-mcp --help` | PASS | `--connect`, `--tools`, `--telegram-safe`, `--with-ask-human` bayrakları doğrulandı (exit 0). |
| 9 | CLI (`mini_harness`) | `tls-keygen` self-signed sertifika üretimi | `mini_harness tls-keygen --out-dir /tmp/mh_qa_tls_... --san 127.0.0.1 --san efeserver` (sonra silindi) | PASS | `server.crt` (542 B, `0644`) ve `server.key` (241 B, `0600`) üretildi, doğrulandı ve `/tmp` dizini silindi. |
| 10 | CLI (`mini_harness`) | `fleet` alt komutu (`profiles`, `list`, `list --json`, `ls --json`) | `MINI_HARNESS_CTL_TOKEN` ortam değişkeni + CA ile `127.0.0.1:7878` (`--tls-server-name efeserver`) sorgusu | PASS | `fleet profiles` boş profil uyarısı verdi; `fleet list` ve `list --json` `efeserver-efeserver-fed0ce` (`online`, `0ms`, `ask`) döndürdü; `fleet ls --json` 91 girdi döndürdü. |
| 11 | CLI (`mini_harness`) | `fleet ls` çıktısının borulanması (SIGPIPE) | `mini_harness fleet ... ls efeserver-efeserver-fed0ce \| head -n 20` | FAIL | `head` pipe'ı kapattığında `failed printing to stdout: Broken pipe (os error 32)` paniği oluştu. |
| 12 | CLI (`mini_harness`) | `ui --help` vs `help ui` & `nvim-bridge --help` | `mini_harness ui --help`, `mini_harness help ui`, `mini_harness nvim-bridge --help` | PARTIAL | `nvim-bridge --help` ve `help ui` doğru; ancak `ui --help` alt komutu doğrudan `nvim-bridge` yardımını (`Usage: nvim-bridge [OPTIONS]`) yazdırıyor. |
| 13 | CLI (`mini_harness`) | `worker` alt komutu (`--help`, `policy-keygen`, `access-log`, `install --dry-run`) | `worker policy-keygen` (`/tmp` içinde, sonra silindi), `worker access-log`, `worker install --dry-run` | PASS | `qa-test.key` (`0600`) ve `qa-test.pub` (`0644`) üretildi; `access-log` `0 entries` okudu; `install --dry-run` systemd unit şablonu üretti. |
| 14 | CLI (`mini_harness`) | İnteraktif REPL, `connect`, `main`, `design`, `advise` canlı ACP turları | İnteraktif TTY / canlı model çağrısı gerektirir | MANUAL | Alt komut yardımları geçti; canlı LLM/ACP oturumu başlatılmadı. |
| 15 | Admin API (`server`) | Kimlik doğrulamasız erişim engeli (`/api/workers`) | Python HTTPS `GET /api/workers` (Bearer olmadan) | PASS | `401 Unauthorized` (`{"error":"authentication required"}`) döndü. |
| 16 | Admin API (`server`) | `Host` başlığı (DNS rebinding) koruması | Python HTTPS `GET /` ve `GET /api/workers` (`Host: evil.example.com:7879`) | PASS | Her iki istek de `403 Forbidden` (`{"error":"invalid Host header"}`) ile reddedildi. |
| 17 | Admin API (`server`) | `GET /` Web UI HTML, güvenlik başlıkları ve CSP nonce | İki ardışık `GET /` isteğiyle başlık ve gövde karşılaştırması | PASS | `200`, `926750` byte, literal `__CSP_NONCE__` yok; iki istekte farklı nonce (`ebf0a55f...` vs `3640c35d...`), `<script nonce=...>` başlıkla eşleşiyor; `nosniff`, `no-referrer`, `no-store` mevcut. |
| 18 | Admin API (`server`) | `GET /api/session` | Python HTTPS Bearer ile `GET /api/session` | PASS | `200`; `authenticated=true`, `level=admin`, `sso_enabled=false`, `totp_enrolled=false`, `shell_recording`, `csrf` alanları döndü. |
| 19 | Admin API (`server`) | `GET /api/overview` | Python HTTPS Bearer ile `GET /api/overview` | PASS | `200`; `acp: {active: 0, max: 8}`, `workers: 1`, `workers_known: 1`, `controllers: 4`, `tokens_active: 2`, `server_version: "0.1.0"`. |
| 20 | Admin API (`server`) | `GET /api/stats` | Python HTTPS Bearer ile `GET /api/stats` | PASS | `200`; `total`, `session_total`, `subagent_total`, `forks`, `fork_fallbacks`, `pool`, `task_trees` anahtarları döndü. |
| 21 | Admin API (`server`) | `GET /api/workers` | Python HTTPS Bearer ile `GET /api/workers` | PASS | `200`; `efeserver-efeserver-fed0ce` (`online=true`, `os=linux`, `arch=x86_64`, `version=0.1.0`, `health_level=ok`, 30 `health_history` noktası). |
| 22 | Admin API (`server`) | `GET /api/inventory` | Python HTTPS Bearer ile `GET /api/inventory` | PASS | `200`; `1` envanter kaydı (`Fedora Linux 43`, kernel `7.3.6-100.fc43.x86_64`, `AMD Ryzen 9 6900HX`, `KINGSTON OM8TAP41024K1-A00`, RPM paket listesi). |
| 23 | Admin API (`server`) | `GET /api/usage` | Python HTTPS Bearer ile `GET /api/usage` | PASS | `200`; `from`, `to`, `group_by`, `rate_limit`, `row_count`, `timeline`, `total`, `usage` döndü. |
| 24 | Admin API (`server`) | `GET /api/audit` | Python HTTPS Bearer ile `GET /api/audit` | PASS | `200`; `records=53`, `write_errors=0`, `path` doğrulandı. |
| 25 | Admin API (`server`) | `GET /api/tokens` ve `GET /api/tokens/presets` | Python HTTPS Bearer ile `GET` | PASS | `200`; `tokens` (`count=2`) ve `presets` döndü (gizli değerler sızdırılmadı). |
| 26 | Admin API (`server`) | `GET /api/connections` | Python HTTPS Bearer ile `GET /api/connections` | PASS | `200`; `connections` listesi döndü. |
| 27 | Admin API (`server`) | `GET /api/approvals` | Python HTTPS Bearer ile `GET /api/approvals` | PASS | `200`; `approvals` listesi döndü. |
| 28 | Admin API (`server`) | `GET /api/recordings` | Python HTTPS Bearer ile `GET /api/recordings` | PASS | `200`; `recordings` listesi döndü. |
| 29 | Admin API (`server`) | `GET /api/settings` | Python HTTPS Bearer ile `GET /api/settings` | PASS | `200`; `fields`, `pending`, `persisted`, `restart_required`, `settings` alanları döndü. |
| 30 | Admin API (`server`) | `GET /api/jobs` | Python HTTPS Bearer ile `GET /api/jobs` | PASS | `200`; `jobs` listesi döndü. |
| 31 | Admin API (`server`) | `GET /api/groups` | Python HTTPS Bearer ile `GET /api/groups` | PASS | `200`; `groups` listesi döndü. |
| 32 | Admin API (`server`) | `GET /api/webhooks` | Python HTTPS Bearer ile `GET /api/webhooks` | PASS | `200`; `webhooks` ve `dead_letters` alanları döndü. |
| 33 | Admin API (`server`) | `GET /api/device-owners` | Python HTTPS Bearer ile `GET /api/device-owners` | PASS | `200`; `device_owners` listesi döndü. |
| 34 | Admin API (`server`) | `GET /api/telegram` | Python HTTPS Bearer ile `GET /api/telegram` | PASS | `200`; `enabled=true`, `mode="poll"`, `bot_username="@aefedrivenotifierbot"`, `token_configured=true`, `metrics` döndü. |
| 35 | Admin API (`server`) | `GET /api/main/prompt` | Python HTTPS Bearer ile `GET /api/main/prompt` | PASS | `200`; `backend="agy"`, `model="gemini-4-neon"`, `busy=false`, `asks=[]`, `pending_approvals=[]`. |
| 36 | Admin API (`server`) | `GET /api/main/history`, `/memory`, `/handoffs`, `/designs` | Python HTTPS Bearer ile `GET` | PASS | 4 uç noktanın tamamı `200` ve beklenen JSON anahtarlarını (`entries`, `memory`, `handoffs`, `designs`) döndürdü. |
| 37 | Admin API (`server`) | `GET /api/projects` ve `GET /api/provision` | Python HTTPS Bearer ile `GET` | PASS | Her ikisi de `200` (`projects`, `requests`) döndürdü. |
| 38 | Admin API (`server`) | `GET /api/totp/status` | Python HTTPS Bearer ile `GET /api/totp/status` | PASS | `200`; `{"enrolled": false, "created_at": null, "recovery_remaining": 0}`. |
| 39 | Admin API (`server`) | `GET /api/runbooks` ve `GET /api/tunnels` | Python HTTPS Bearer ile `GET` | PASS | Her ikisi de `200` (`runbooks`, `tunnels`) döndürdü. |
| 40 | Admin API (`server`) | `GET /api/tasks`, `GET /api/exec`, `GET /api/agent/config` | Python HTTPS Bearer ile `GET` | PASS | `tasks` (`count=3`), `exec` (`bulks`), `agent/config` (`agy` ve `claude` katalogları) `200` döndü. |
| 41 | Admin API (`server`) | Canlı worker uçları (`/logs`, `/processes`, `/sessions`, `/shells`, `/files`) | Python HTTPS Bearer ile `efeserver-efeserver-fed0ce` sorguları | PASS | 5 uç nokta da `200` döndü (`files` -> 91 girdi, `logs/processes/sessions/shells` -> boş listeler). |
| 42 | Admin API (`server`) | SSE akışları (`/api/events`, `/api/agent/stream`, `/api/main/stream`) | Python HTTPS Bearer ile bağlantı ve başlık/ilk satır kontrolü | PASS | Üçü de `200`, `Content-Type: text/event-stream; charset=utf-8`, `Cache-Control: no-store`; `/api/main/stream` `id: 1` akıttı. |
| 43 | Admin API (`server`) | Mutating/Step-Up/RBAC/OIDC/TOTP/VNC/RDP/WebSocket/Telegram Webhook uçları | Canlı sistemde yan etki/dış servis (IdP, guacd, TOTP, kill/revoke) riski nedeniyle çalıştırılmadı | MANUAL | Kodda (`api.rs`, `rbac.rs`, `rmm_api.rs`, `main_api.rs`, `oidc.rs`, `totp.rs`, `vnc.rs`, `rdp.rs`, `shell.rs`) tanımlı. |
| 44 | Worker (`worker`) | Canlı `efeserver-efeserver-fed0ce` worker servisi, Ed25519 kimlik & yetenekler | `systemctl --user status` + `/api/workers` + `fleet list --json` | PASS | Aktif servis (`active (running)`), `identity_status=active`, `control/files/introspect/prompt/remote_approval/sessions/shell_pty/shell_reattach/upload=true`, `permission=ask`. |
| 45 | Worker (`worker`) | Donanım/OS/Yazılım envanteri toplama | `/api/inventory` çıktısı incelemesi | PASS | `Fedora Linux 43`, `AMD Ryzen 9 6900HX`, 16 çekirdek, NVMe disk, NIC MAC bilgileri, RPM yazılım listesi ve kullanıcılar (`logged_in: ["efe"]`) toplandı. |
| 46 | Worker (`worker-lite`) | `worker-lite` izolasyonu ve debug ikili çalışması | `cargo tree -p worker-lite --edges normal --depth 2` + `./target/debug/worker-lite --version/--help` | PASS | Bağımlılık ağacında `harness-agent`, `acp`, `server`, `shell-pty` yok; `--help` tüm worker seçeneklerini ve alt komutlarını (`install`, `uninstall`, `policy-keygen`, `policy-sign`, `access-log`) sundu. |
| 47 | Worker (`worker-lite`) | `worker-lite` release kurulumu | `ls target/release/worker-lite /home/efe/.local/bin/worker-lite` | PARTIAL | `target/debug/worker-lite` mevcut; release derlemesi ve `~/.local/bin/worker-lite` kurulumu yapılmamış. |
| 48 | Worker (`worker`) | Signed policy (`policy-sign`), KVKK consent hook, port forward, PTY shell, self-update | Canlı worker üzerinde kalıcı değişiklik / uzak oturum gerektirdiğinden çalıştırılmadı | MANUAL | `crates/worker/src/{policy_cli,desktop_consent,update,fleet/pty}.rs` ve `crates/harness-core/src/{policy,kvkk}.rs` içinde mevcut. |
| 49 | Core (`harness-core`) | Toolset/ToolGroup çözümü, `WorkspaceGuard` ve `bwrap` sandbox | `mcp-serve --tools read-only`, `tool read /etc/passwd`, `tool shell -- echo qa_shell_ok` | PASS | `read-only` tam olarak `ls/read/search` verdi; kaçış reddedildi; `bwrap (net=off)` çalıştı. |
| 50 | Core (`harness-core`) | `.cast` kayıt, PROXY protocol v1/v2, `lease` & `ScopeSet`, `update` doğrulama | Yalnızca kaynak incelemesi | MANUAL | `crates/harness-core/src/{cast,proxy_proto,lease,update}.rs` içinde tanımlı; canlı/birim test koşulmadı. |
| 51 | Diagnostics (`harness-diag`) | Redacting `LogLayer`, `LogStore` halka tamponu, panic hook, `stdio_guard` | Yalnızca kaynak incelemesi | MANUAL | `crates/harness-diag/src/{lib,layer,store,panic,stdio_guard}.rs` içinde tanımlı; `cargo test -p harness-diag` çalıştırılmadı. |
| 52 | REPL Core (`repl-core`) | Sans-IO `ReplCore`, 29 `SLASH_COMMANDS` + `!cmd`, `ApprovalQueue`, `PathConfiner`, `SessionLock`, `TranscriptReducer` | Yalnızca kaynak incelemesi | MANUAL | `crates/repl-core/src/{core,slash,approval,confiner,lock,reducer,record}.rs` içinde tanımlı; birim test koşulmadı. |
| 53 | Agent (`harness-agent`) | Çoklu backend (`agy`, `gemini`, `claude`, `claude-adapter`, `opencode`, `custom`) ve `roles` (`coder`, `designer`, `fast`, `custom`) | `mini_harness settings show` + `GET /api/agent/config` | PASS | Tüm backend katalogları, reasoning seviyeleri ve rol eşlemeleri (`settings.json` ve API üzerinden) doğrulandı. |
| 54 | Agent (`harness-agent`) | Subagent havuzu, usage/prompt-cache tracker, primer & MCP araç köprüsü | `GET /api/stats` + `mini_harness settings show` + `mcp-serve` | PASS | Havuz limitleri (`max_pool_size=8`, `max_sessions_served=32`, `ttl=300s`), `usage` sayaçları ve `mcp-serve` JSON-RPC yanıtları doğrulandı. |
| 55 | Workflow (`workflow-core`) | `WorkflowRegistry` (`direct`, `design_loop`) ve `MainAgentHub` entegrasyonu | `GET /api/main/{prompt,history,memory,handoffs,designs}` + `workflow-core/src/lib.rs` | PASS | `direct` ve `design_loop` kayıtlı; `MainAgentHub` (`agy/gemini-4-neon`) çalışır durumda ve SSE `id: 1` yayını aktif. |
| 56 | Workflow (`workflow-core`) | Çok turlu `design_loop` yürütmesi ve panel oylaması | Canlı çoklu ACP ajan turu gerektirir | MANUAL | `workflow-core/src/design_loop.rs` ve `client/src/design.rs` içinde tanımlı. |
| 57 | Neovim UI (`client`) | Lua birim & entegrasyon test paketi | `nvim --headless -u NONE -l crates/client/nvim/tests/run.lua` | PASS | **66 tests, 0 failed** (`chat`, `prompt`, `logger`, `picker`, `debug`, `shell`, `cast`, `sidebar`, `health`, `diff`, `rpc`, `store`, `init`, `volt_dashboard`). |
| 58 | Neovim UI (`client`) | `nvim_launcher` gömülü runtime çıkarma & headless açılış | `XDG_CACHE_HOME=/tmp/... mini_harness ui -- --headless +qa!` | PASS | 35 gömülü dosya (`0.1.0-cf6d03aba098504e` hash dizinine) `0700` izinle çıkarıldı ve Neovim temiz kapandı. |
| 59 | Neovim UI (`client`) | `:checkhealth mini_harness` | `nvim_launcher` ile headless `+checkhealth mini_harness` çıktısı | PASS | 6/6 OK: Neovim `0.11.6`, `v:servername` boş, `exrc=false`, `modeline=false`, `shadafile=NONE`, markdown treesitter parser mevcut. |
| 60 | Neovim UI (`client`) | İnteraktif Neovim TUI (paneller, Volt dashboard, palet, diff, float_term, cast) | Etkileşimli terminal UI gerektirir | MANUAL | Lua testleri tüm modülleri headless mock'ladı; canlı TTY görsel oturum başlatılmadı. |
| 61 | Web UI (`web/`) | Tek dosya Vite/Vue 3 bundle (`web/dist/index.html`) ve canlı HTTPS sunumu | `ls -la web/dist/index.html` + `https://127.0.0.1:7879/` karşılaştırması | PASS | `web/dist/index.html` (926,712 B) sunucu tarafından `926,750` B olarak gerçek rastgele CSP nonce ile servis ediliyor. |
| 62 | Web UI (`web/`) | 16 Vue Router SPA görünümü ve bileşenleri (`Dashboard`, `Workers`, `Inventory`, `Usage`, `Tasks`, `BulkExec`, `Runbooks`, `Tokens`, `Audit`, `Recordings`, `Telegram`, `Security`, `Agent`, `MainAgent`, `Projects`, `Connections`) | Tarayıcı etkileşimi gerektirir (`web/src/router.ts` doğrulandı) | MANUAL | Bundle servis ediliyor ve API uçları canlı; tarayıcı DOM/WebSocket etkileşimi manuel doğrulanmalı. |
| 63 | Server (`telegram`) | Telegram bot köprüsü (`poll` modu, `@aefedrivenotifierbot`) | `GET /api/telegram` | PASS | `enabled=true`, `mode="poll"`, `messages_sent=7`, `updates_received=6`, `poll_errors=0`, `conflicts_409=0` doğrulandı; canlı Telegram mesajlaşması ve callback butonları MANUAL. |

---

## Live MainAgent Self-Test (Dogfooding on `efeserver`, 2026-12-08)

Sent read-only self-test prompt via `POST https://127.0.0.1:7879/api/main/prompt` (`202 Accepted`, completed in ~32s):

| # | MainAgent MCP Tool | Durum | Canlı Sonuç |
|---|---|---|---|
| 1 | `fleet list` | **PASS** | `efeserver-efeserver-fed0ce` (`online`, `perm=ask`, **`cwd=/home/efe`** görünür, `ACP: 0/8`) |
| 2 | `project list` | **PASS** | `mini-harness` (`worker_id=efeserver-efeserver-fed0ce`, `subdir=projeler/mini_harness`, `status=active`) |
| 3 | `admin_tokens list` | **PASS** | 2 token metadata döndü, sıfır secret sızıntısı *(not: tükenmiş/süresi dolmuş `tk_a0d3ff35` `status: "active"` gösteriyor)* |
| 4 | `provision status` | **PASS** | `[]` |
| 5 | `handoff status` | **PASS** | `h-8ed2fbd2a7f8b127` (`project_id=mini-harness`, `state=failed`, neden: `peer closed connection without sending TLS close_notify / unexpected-eof`) |
| 6 | `main_memory list` | **PASS** | `[]` |

### MainAgent'ın Kendi Gözünden Tespit Ettiği Eksikler & Canlı Hatalar
1. **BUG — `handoff` TLS `unexpected-eof`:** `h-8ed2fbd2a7f8b127` (`direct` handoff → worker `efeserver-efeserver-fed0ce`) `peer closed connection without sending TLS close_notify` hatasıyla düşmüş — kök neden incelenip 03:52 dalgasında düzeltilecek.
2. **Eksik — `approvals list`:** `project annotate` için `approval_id` gerekiyor ama bekleyen onayları listeleyen salt-okunur araç yok.
3. **Eksik — Salt-okunur `diagnostics` / `logs` aracı:** Handoff/worker hatalarını teşhis edebilmek için son worker logları / audit / görev detayları okunamıyor.
4. **Eksik — `schedule` / `timer` MCP aracı:** Gecikmeli hatırlatma / periyodik kontrol zamanlayıcısı yok (`TODO.md`'ye eklendi).
5. **Eksik — Tanımlı `panels` / `backends` keşif aracı:** `design_loop` panelleri ve kurulu ACP backend/model seçeneklerini listeleyen salt-okunur araç yok.


---

## Düzeltme & Tekrar Doğrulama (2026-12-08)

İlk özellik matrisi taraması ve canlı `MainAgent` öz-testinde tespit edilen bulgular ile yeni özellikler uygulanıp `efeserver` üzerinde canlı doğrulandı:

| Konu | Durum | Doğrulama Özeti |
|---|---|---|
| `#11` `fleet ls` BrokenPipe panik (`ctl.rs:1787`) | ✅ Düzeltildi | `mini_harness fleet ... ls efeserver-efeserver-fed0ce \| head -n 3` → `PIPE_EXIT=0` |
| `#12` `mini_harness ui --help` (`nvim_launcher.rs`) | ✅ Düzeltildi | `Usage: mini_harness ui [BRIDGE_OPTIONS] ...` temiz çıktı |
| `#47` `worker-lite` release binary | ✅ Düzeltildi | `/home/efe/.local/bin/worker-lite` kuruldu; `ISOLATION_OK_AGENT`, `ISOLATION_OK_FEATURES`, `WORKER_LITE_SKILL_STRINGS=0` |
| Ed25519 `wid:` sidecar auth (`remote.rs:304`) | ✅ Düzeltildi | `fleet.inventory` doğrulaması ile canlı `fleet prompt` → `PONG` |
| `ToolGroup::Telegram` + `setMyCommands` + `telegram` MCP | ✅ Eklendi & Canlı | `GET /api/telegram/commands` → `200` (`/status`, `/approvals`, `/cancel` startup senkronlu); `@aefedrivenotifierbot` `conflicts_409=0` |
| MainAgent `schedule` zamanlayıcı MCP | ✅ Eklendi & Testli | `<data>/main_agent/schedules.json` (`0600`), restart kurtarma ve Telegram yanıt yönlendirmesi test edildi |
| MainAgent & Middle Manager Auto-Compact | ✅ Eklendi & Testli | `MainAgentHub` checkpoint + worker Claude `/compact` otomatik tetikleme test edildi |
| `approvals_list` & `diagnostics` MainAgent araçları | ✅ Eklendi & Testli | Bekleyen onay ve panel/backend keşfi eklendi |
| Faz 5b İzole Skill Sistemi (`main:`/`project:`/`user:`/`repo:`) | ✅ Eklendi & Canlı | `GET /api/main/skills` ve `GET /api/projects/mini-harness/skills` → `200`; `is_protected_skill_path` koruması; Opus güvenlik denetimi: `NO CRITICAL/HIGH FINDINGS` |
| Tüm Workspace Testleri & Neovim Testleri | ✅ Geçti | `cargo check --workspace --all-targets`: 0 uyarı/hata; `cargo test --workspace`: **1,018 passed, 0 failed**; Neovim Lua: **66 passed, 0 failed** |
