# `mini_harness` — Mimari Yeniden Yapılandırma ve Neovim Entegrasyon Raporu (`agy-cli` Görev Özeti)

## 1. Proje Bağlamı ve Hedef

`mini_harness`, Rust ile yazılmış, **ACP (Agent Client Protocol) v1** ve dahili **MCP stdio sunucusu** üzerinden birden fazla AI ajanını (`agy`/Gemini, Claude, OpenCode) ortak bir tool motoruyla (`ls`, `read`, `edit`, `search`, `shell`) birleştiren bir sistemdir.

### Projenin Evrimi ve Temel Problem
* Düşük RAM'li sanal makinelerde (ör. 3 GB RAM) JS/Node tabanlı AI ajanlarının (`agy`, `claude`, `opencode`) aynı anda çalışması ~1 GB'a yakın bellek tüketmektedir.
* Bu sorunu çözmek için proje, ağır ajan süreçlerini yerel/merkezi makinede veya uzak sunucuda tutup sanal makineleri hafif bir **worker daemon** üzerinden yöneten, yerel çalışma modu da bulunan **AI destekli bir Fleet Manager / RMM** yapısına evrilmiştir.
* Mevcut kod tabanında `src/ui.rs` (~167 KB) ve `src/repl.rs` (~173 KB) toplamda ~340 KB'lık bir arayüz yükü oluşturmaktadır. Buna ek olarak sıfırdan bir Admin TUI yazmak veya `ratatui` üzerinde karmaşık bir TUI sürdürmek yerine, **izole bir Neovim arayüzü + Rust temelli state motoru** mimarisine geçilmesine karar verilmiştir.

---

## 2. Alınan Kesin Mimari Kararlar

* **Neovim forklanmayacak:** C/LuaJIT/runtime bakım yükü nedeniyle Neovim forku yapılmayacak; sistemdeki mevcut `nvim` binary'si izole şekilde kullanılacak.
* **TUI (`src/ui.rs`) tamamen emekliye ayrılacak:** `TODO.md` içindeki "OpenCode Tarzı TUI Yeniden Tasarımı (T1–T6)" maddeleri **iptal edilmiştir**. `ratatui`, `crossterm`, `pulldown-cmark`, `syntect` ve `nucleo-matcher` gibi TUI bağımlılıkları kod tabanından temizlenecektir.
* **REPL (`src/repl.rs`) korunacak:** Neovim bulunmayan ortamlar, hızlı SSH oturumları ve `-p` (one-shot) otomasyon çağrıları için hafif yedek CLI olarak bırakılacaktır.
* **Web Paneli korunacak:** Mevcut `admin/http.rs` ve `admin/api.rs` altyapısı, tarayıcı tabanlı RMM işleri (ileride noVNC/RDP, ağır envanter tabloları) için arka planda hazır tutulacaktır.
* **Ana Etkileşimli İstemci → İzole Neovim (`NVIM_APPNAME`) + Rust State:** Hem yerel AI harness deneyimi (chat, streaming, diff onayı) hem de Fleet/Admin yönetimi (worker listesi, görevler, onay kuyruğu, uzak PTY shell) tamamen Neovim içine taşınacaktır.

---

## 3. Mevcut Kod Tabanı Envanteri (`src/`)

Kod tabanı şu an tek bir crate içinde 61 dosyadan oluşmaktadır:

| Modül / Dosya | Boyut | Sorumluluk |
|---|---|---|
| `src/main.rs`, `lib.rs`, `config.rs`, `settings.rs` | ~128 KB | CLI giriş noktası, konfigürasyon ve ayar yönetimi |
| `src/rpc.rs`, `tls.rs`, `remote.rs` | ~70 KB | Çift yönlü JSON-RPC 2.0 (NDJSON) transport, TLS ve uzak ACP köprüsü |
| `src/mcp.rs` | ~21 KB | Dahili MCP stdio tool sunucusu (`mini_harness mcp-serve`) |
| `src/session.rs`, `history.rs` | ~69 KB | Oturum yaşam döngüsü, JSONL geçmiş ve replay |
| `src/ui.rs` *(SİLİNECEK)* | ~167 KB | Mevcut Ratatui TUI monoliti |
| `src/repl.rs` *(KORUNACAK)* | ~173 KB | Metin tabanlı REPL ve `-p` one-shot akışı |
| `src/acp/{mod,callbacks,types}.rs` | ~168 KB | ACP v1 istemcisi, callback'ler ve wire tipleri |
| `src/backends/{mod,gemini,claude,opencode}.rs` | ~31 KB | Backend adaptörleri (`agy`, `claude`, `opencode`) |
| `src/tools/{mod,ls,read,edit,search,shell,ignore,roles,subagent,subagent_pool,fleet}.rs` | ~308 KB | `WorkspaceGuard`, dosya/shell araçları, rol tabanlı subagent havuzu ve fleet tool'ları |
| `src/fleet/{mod,proto,identity,redact,health,pty,registry,inventory,audit,runbooks,task_history,tokens,ctl,worker,server}.rs` | ~965 KB | Fleet protokolü, Ed25519 kimlik, PTY, envanter, audit, runbook, ctl istemcisi, worker daemon ve merkezi sunucu |
| `src/admin/{mod,http,api,auth,rbac,agent,tools,workers,bulk,shell,recording}.rs` | ~494 KB | HTTP/Web panel API'si, RBAC, step-up auth, admin agent, toplu exec ve asciinema kayıt |

---

## 4. Hedef Cargo Workspace ve Binary Yapısı

Monolitik yapı, hem 3 GB'lık sanal makinelerde RAM/disk tasarrufu sağlamak hem de derleme sürelerini düşürmek için tek bir Cargo Workspace altında 1 ortak kütüphane ve 4 bağımsız binary'ye bölünecektir:

| Crate / Binary | İçereceği Modüller | Amaç ve Özellikler |
|---|---|---|
| **`harness-core`** *(lib)* | `rpc.rs`, `tls.rs`, `fleet/{proto,identity,redact}.rs`, `tools/{mod,ls,read,edit,search,shell,ignore}.rs` | Tüm binary'lerin paylaştığı protokol, güvenlik (`WorkspaceGuard`, Ed25519) ve temel dosya/komut motoru. |
| **`worker-lite`** *(bin)* | `harness-core` + `fleet/worker.rs` (ACP & PTY kapalı) + `fleet/health.rs` | Düşük RAM'li VM'ler için ultra hafif ajan. Sadece `exec`, dosya aktarımı (`push`/`pull`), sağlık metrikleri ve envanter sunar. |
| **`worker`** *(bin)* | `worker-lite` + `fleet/pty.rs`, `acp/`, `backends/`, `mcp.rs` | Üzerinde yerel ACP ajanları ve interaktif PTY shell (`shell-pty` feature) çalıştırabilen tam yetkili worker. |
| **`server`** *(bin)* | `harness-core` + `fleet/{server,audit,inventory,registry,runbooks,task_history,tokens}.rs` + `admin/*` | Merkezi fleet koordinatörü, RBAC, onay kuyruğu, görev geçmişi ve Web/HTTP API sunucusu. |
| **`client`** *(bin)* | `harness-core` + `fleet/ctl.rs`, `acp/`, `backends/`, `session.rs`, `history.rs`, `settings.rs`, `tools/{subagent,subagent_pool,fleet,roles}.rs`, `repl.rs`, **`nvim_bridge.rs`** | Neovim ile stdio JSON-RPC konuşan headless harness + fleet istemcisi, `NVIM_APPNAME` launcher'ı ve yedek REPL. |

---

## 5. İzole Neovim + Rust State Mimarisi

### 5.1. Sıfır Çakışma (`NVIM_APPNAME` + Rust Launcher)
* Kullanıcının bilgisayardaki kişisel Neovim konfigürasyonuyla (`~/.config/nvim`) hiçbir eklenti veya keymap çakışması olmaması için Neovim'in yerel `NVIM_APPNAME` mekanizması kullanılacaktır.
* Minimal Lua runtime dosyaları (`init.lua` ve yardımcı modüller) `include_str!` veya `rust-embed` ile doğrudan `client` binary'sine gömülecektir.
* `client ui` (veya varsayılan etkileşimli komut) çalıştırıldığında:
  1. Gömülü Lua dosyaları sürüm/hash bazlı bir cache dizinine (ör. `~/.cache/mini-harness/nvim-rt/`) çıkartılır.
  2. Sistemdeki `nvim` şu ortam değişkeni ve argümanlarla başlatılır:
     ```bash
     NVIM_APPNAME=mini-harness nvim -u ~/.cache/mini-harness/nvim-rt/init.lua --cmd "set rtp^=~/.cache/mini-harness/nvim-rt"
     ```

### 5.2. İletişim Protokolü (`nvim-oxi` Yerine Stdio JSON-RPC)
* `nvim-oxi` (C ABI bağımlılığı, Neovim sürüm kırılmaları, Tokio köprü zorluğu) **kullanılmayacaktır**.
* Mevcut `src/rpc.rs` (çift yönlü JSON-RPC 2.0 / NDJSON) altyapısı kullanılacaktır.
* Lua tarafı `vim.fn.jobstart({ "<client_exe>", "nvim-bridge", ... }, { rpc = false, ... })` ile Rust backend'ini başlatıp `stdin`/`stdout` üzerinden NDJSON mesajlaşması yapacaktır.

### 5.3. Tek Yönlü State Modeli (Aptal View, Akıllı Backend)
* **Tüm state Rust'ta tutulur:** Aktif ACP oturumu, streaming mesaj geçmişi, worker envanteri, onay kuyruğu (`ApprovalCard` verisi), seçili backend/model/reasoning, token kullanım/cache istatistikleri ve ayarlar tamamen Rust struct'larında yaşar.
* **Lua sadece niyet (intent) gönderir:** Kullanıcı aksiyonları (`ui/action` — ör. `send_prompt`, `approve`, `reject`, `switch_model`, `drain_worker`, `open_shell`) JSON-RPC ile Rust'a iletilir.
* **Rust sadece görünüm güncellemesi (patch) gönderir:** State değiştiğinde Rust, hedef mantıksal panelin (`chat`, `workers`, `approvals`, `settings`, `logs`) yeni satırlarını ve highlight (`extmark`) aralıklarını yollar; Lua sadece `nvim_buf_set_lines` ve `nvim_buf_set_extmark` uygular.

### 5.4. Gizli Buffer (Hidden Panel) Mimarisi
* Paneller (Worker durumu, Ayarlar, Onay Kuyruğu, Loglar, Uzak PTY/REPL) kapatıldığında süreçlerin veya verilerin ölmemesi için Neovim'in buffer/window ayrımı kullanılacaktır:
  * `buflisted = false` (Normal `:ls` ve `:bnext` akışından gizli).
  * `bufhidden = "hide"` (Pencere kapatıldığında buffer ve içindeki terminal/state bellekte yaşamaya devam eder).
  * `buftype = "nofile"` (Scratch paneller için) veya `buftype = "terminal"` (Uzak PTY/REPL için).
* Buffer'lar ekranda kapalıyken bile Rust'tan gelen güncellemelerle arka planda güncellenmeye devam eder; kısayolla pencere (floating window veya split) tekrar açıldığında en güncel durum sıfır gecikmeyle görünür.

### 5.5. Native Neovim Yeteneklerinin Kullanımı
* **Uzak PTY Shell:** Ayrı terminal emülatörü yazılmaz; Lua içinden `vim.fn.termopen({ "<client_exe>", "shell", worker_id })` ile gizlenebilir bir terminal buffer'ı açılır.
* **Diff ve Kod İnceleme:** `edit` tool onaylarında Rust eski/yeni içeriği gönderir; Lua iki scratch buffer üzerinde Neovim'in kendi native diff görünümünü (`diffthis`) açar.
* **Syntax Highlighting:** `syntect` yerine Neovim'in yerleşik Tree-sitter motoru kullanılır.

---

## 6. Uygulama Yol Haritası (`agy-cli` İçin Fazlar)

### Faz 1 — Cargo Workspace Bölünmesi ve TUI Temizliği
1. Kök `Cargo.toml`'u workspace'e çevir; `crates/harness-core`, `crates/worker`, `crates/server`, `crates/client` (ve `worker-lite` feature/binary ayrımı) yapısını kur.
2. `src/ui.rs` dosyasını ve TUI bağımlılıklarını (`ratatui`, `crossterm`, `pulldown-cmark`, `syntect`, `nucleo-matcher`) kaldır.
3. `src/repl.rs`'yi `client` crate'ine taşı; `cargo build --workspace` ve mevcut tüm birim/entegrasyon testlerinin geçtiğini doğrula.
4. `worker-lite` binary'sinin ACP/PTY bağımlılığı içermediğini `cargo tree` ile doğrula.

### Faz 2 — `nvim_bridge` Protokolü ve Rust State Motoru
1. `crates/client/src/nvim_bridge.rs` altında tek yönlü state makinesini (`AppState`) ve NDJSON RPC döngüsünü kur.
2. Temel RPC mesaj şemasını tanımla:
   * **Lua → Rust:** `ui/init`, `ui/action` (prompt, cancel, approve/reject, model/role/mode switch, worker control, panel toggle/refresh).
   * **Rust → Lua:** `view/patch` (panel adı, satırlar, extmark highlight'ları), `view/toast` (bildirimler), `view/open_diff` (eski/yeni içerik + onay id), `view/open_term` (uzak PTY shell komutu).
3. Mevcut `session.rs`, `fleet/ctl.rs` ve `admin/api.rs` istemci akışlarını `AppState`'e bağla.

### Faz 3 — Gömülü Lua Runtime ve `NVIM_APPNAME` Launcher
1. `crates/client/nvim/` altında minimal Lua modüllerini oluştur:
   * `init.lua`: İzole ayarlar, temel keymap'ler ve `nvim-bridge` başlatıcı.
   * `rpc.lua`: `jobstart` + NDJSON satır ayrıştırıcı ve gönderici.
   * `panels.lua`: Gizli buffer yöneticisi (`buflisted=false`, `bufhidden="hide"`) — `chat`, `workers`, `approvals`, `settings`, `logs` ve `term` panelleri için toggle/patch fonksiyonları.
   * `diff.lua`: Native `diffthis` onay görünümü.
2. `client` binary'sine `include_str!` / `rust-embed` ile Lua dosyalarını göm ve `NVIM_APPNAME=mini-harness` launcher alt komutunu ekle.

### Faz 4 — Kod Tabanında Kalan Öncelikli TODO'lar (Referans)
Yeni mimari oturduktan sonra `TODO.md`'den devam edilecek kritik açık maddeler:
* **Kullanılabilirlik & Pratik Güvenlik (Öncelikli):** `U1` (güvenlik profilleri: `dev|lan|internet`), `U4` (tek komutla `worker install`), `U5` (`serve init` + `serve.toml`), `U6` (`fleet login` profilleri), `U7` (yol gösterici hata mesajları), `U8` (`ask` modunda exec onayının kuyruğa düşmesi), `U11` (PROXY protocol desteği).
* **Kritik Hatalar / Pürüzler:** `D7` (ask modunda MCP tool'larının çift onay istemesi), `D4` (git worktree içinde bwrap sandbox), `D8` (`fleet push/pull` hata/izin pürüzleri), `D3` (tool çıktı limitlerinin tek ayarda toplanması).
* **Prompt Cache & Subagent Optimizasyonu:** `C11` (görevler arası sıcak süreç havuzu), `C12` (tek süreçte çoklu oturum), `C13` (ortak havuz + ortak bütçe), `C15` (proje primer + oturum çatallama).
* **Güvenlik & RMM (Sonraki Aşamalar):** `G14` (worker yerel politika dosyası), `G15` (göreve bağlı süreli izinler), `R1–R12` (port yönlendirme, noVNC, Windows/macOS worker, envanter, KVKK).
