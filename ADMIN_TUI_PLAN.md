# Admin Panel TUI & Doğrudan Worker Erişimi — Uygulama Planı (Opus Revizyonlu)

Bu plan, `mini_harness` Web Admin Panelinin tüm özelliklerini terminalde sunan **Admin TUI istemcisini (Faz 1)** ve hemen ardından hem **Admin TUI** hem **Vue 3 Admin Web Paneli** üzerinden worker'lara **doğrudan prompt gönderme ve shell erişimi (Faz 2)** eklenmesini sıfır refactoring ile mümkün kılacak ortak mimariyi tanımlar.

> [!IMPORTANT]
> **Bağımsız İstemci Modeli & Slim Build:**
> - `mini_harness admin-tui` (alias: `admin`) **yeni bir admin sunucusu başlatmaz**. Zaten `mini_harness serve --admin-listen ...` (veya `--admin-unix-socket ...`) ile çalışan admin sunucusuna **TCP port (`http://`/`https://`)** veya **Unix domain socket** üzerinden bağlanan bağımsız bir istemcidir.
> - HTTP/TLS, Base64, WebSocket ve PTY için tekerleği yeniden icat etmeyiz; standart Rust crate'lerini **`optional = true`** olarak yalnızca ilgili feature'lara bağlarız (`reqwest`, `base64`, Faz 2b'de `tokio-tungstenite` ve `libc`). Böylece slim `worker` binary'si (~3.4 MB) bunların hiçbirini çekmez, `tui` build'i de `rcgen` veya gömülü HTML çekmez.

---

## 1. Mimari Genel Bakış

```mermaid
flowchart LR
    subgraph ClientSide["İstemci Tarafı (feature = tui)"]
        TUI["Admin TUI (ratatui)"]
        State["Pure Reducer State + AgentConsoleView"]
        HTTP["AdminClient (reqwest + rustls + SSE + Unix Socket)"]
        TUI --> State --> HTTP
    end

    subgraph WebSide["Web Tarafı (feature = admin-web)"]
        Vue["Vue 3 + Pinia SPA"]
    end

    subgraph ServerSide["Sunucu Tarafı (serve --admin-listen / --admin-unix-socket)"]
        API["Admin HTTP/SSE/WS API (ayrı stream semaphore)"]
        Agent["AdminAgent (epoch + oldest_id + secret claim)"]
        WM["[Faz 2] AdminWorkerManager (TaskOwner::Admin)"]
        Fleet["FleetState::start_prompt -> TaskHandle"]
        API --> Agent
        API --> WM
        Agent --> Fleet
        WM --> Fleet
    end

    HTTP -->|"TCP HTTP/HTTPS veya Unix Socket + Bearer + SSE / WS"| API
    Vue -->|"Cookie + CSRF + WS Ticket + SSE / WS"| API
    Fleet -->|"Fleet RPC / TLS (kredi pencereli)"| W1["Worker 1 (bwrap/perm/opt-in)"]
    Fleet -->|"Fleet RPC / TLS (kredi pencereli)"| W2["Worker 2 (bwrap/perm/opt-in)"]
```

---

## 2. CLI Arayüzü, Bağlantı Modları & Feature Bağımlılıkları

### 2.1 Yeni Alt Komut (`src/main.rs`)

`#[cfg(feature = "tui")]` altında `Commands::AdminTui` (`admin-tui`, alias: `admin`) alt komutu eklenecek:

```bash
# TCP port üzerinden (lokal veya uzak):
mini_harness admin-tui 127.0.0.1:7879 --token-file ~/.mini_harness/admin.token
mini_harness admin-tui https://sunucu.ornek:7879 --tls-ca ca.pem --token-file admin.token

# Unix domain socket üzerinden (aynı makinede port açmadan, 0600 izinli):
mini_harness admin-tui --unix-socket /run/mini_harness/admin.sock --token-file admin.token
```

| Seçenek | Ortam Değişkeni | Açıklama |
|---|---|---|
| `[ADDR]` / `-s` / `--connect` | `MINI_HARNESS_ADMIN_ADDR` | `http://`, `https://` veya çıplak `host[:port]` (varsayılan port: `7879`, `DEFAULT_ADMIN_PORT` feature dışına taşınır). |
| `--unix-socket <PATH>` *(Unix)* | `MINI_HARNESS_ADMIN_SOCKET` | Sunucunun `--admin-unix-socket <PATH>` ile dinlediği Unix domain socket'e doğrudan bağlanır (`ADDR` ile karşılıklı dışlayıcı). |
| `--token-file <PATH>` | `MINI_HARNESS_ADMIN_TOKEN_FILE` | Önerilen yöntem; Unix'te `mode & 0o077 == 0` izin kontrolü uygulanır. |
| `--token <TOKEN>` | `MINI_HARNESS_ADMIN_TOKEN` | Doğrudan token; kullanıldığında `ps`/history uyarısı basar. Hiçbiri yoksa ve stdin TTY ise raw mode'a girmeden maskeli interaktif prompt açılır. |
| `--tls*` (`TlsClientArgs`) | — | `https://` şemasında TLS otomatik açılır; `--tls-ca` özel root CA, `--tls-insecure` self-signed geliştirme sertifikası için. |
| `--host <HOST>` | — | SSH port-forward veya reverse proxy arkasında `Host` başlığını override eder (`AdminAuth::check_host` uyumu). |
| `--insecure-http` | — | Loopback dışı düz `http://` adresine Bearer token göndermek için zorunlu açık onay bayrağı. |
| `--thoughts` | — | Agent ekranında düşünce (thought) bloklarının başlangıç görünürlüğü (varsayılan: açık). |

*(Sunucu tarafına da Unix platformlarda isteğe bağlı `--admin-unix-socket <PATH>` eklenebilir: dosya `0600` izinle açılır, TCP port açmadan aynı makineden güvenli yerel yönetim sağlar.)*

### 2.2 Standart Optional Bağımlılıklar & Feature Matrisi (`Cargo.toml`)

Tekerleği yeniden icat etmek yerine yerel Cargo cache'inde zaten hazır olan standart crate'ler `optional = true` olarak eklenir:

| Crate | Optional / Feature | Ne İşe Yarar? | Slim `worker` Etkisi |
|---|---|---|---|
| `reqwest` (`0.12`, `default-features = false`, `features = ["rustls-tls-webpki-roots", "json", "stream"]`) | `tui` | HTTP/1.1 + HTTP/2, TLS/custom CA, chunked, timeout, streaming gövde, Unix socket (`ClientBuilder::unix_socket`). | **0 byte** |
| `base64` (`0.22`) | `tui`, `server` *(ve Faz 2'de `worker`)* | OSC-52 clipboard ve Faz 2 exec/shell binary taşıması. | Faz 1'de **0 byte** |
| `tokio-tungstenite` (`0.28`/`0.29`) *(Faz 2b)* | `server`, `tui` | Standart RFC 6455 WebSocket sunucu + istemci (handshake, masking, ping/pong, close, fragmentation). | **0 byte** |
| `libc` (`0.2`) *(Faz 2b)* | `shell-pty = ["worker", "dep:libc"]` | `openpty`, `setsid`, `TIOCSCTTY`, `TIOCSWINSZ`. | Slim `worker`'da **0 byte** |

### 2.3 Ortak Wire DTO'lar (`src/admin_proto.rs`)

- Yalnızca `serde` + `serde_json` kullanır; `#[cfg(any(feature = "server", feature = "tui"))]` ile açılır (`admin-web` zaten `server`'ı içerdiğinden yeterli).
- **DTO Kaymasını Önleme:** Sunucu ([src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs), [src/admin/agent.rs](file:///home/efe/projeler/mini_harness/src/admin/agent.rs)) anlık `json!` yerine **doğrudan `admin_proto` struct'larını serialize eder** (`Serialize + Deserialize` + round-trip testleri).
- `AdminAgentEvent` payload'ı tipli `#[serde(tag = "kind")]` enum + ileriye uyumlu `#[serde(other)] Unknown` varyantı taşır.

---

## 3. Faz 1 Öncesi Kritik Sunucu Düzeltmeleri (`src/admin/`)

Admin TUI ve çoklu istemci (Web + TUI aynı anda açık) kararlılığı için Faz 1'in başında yapılacak 4 hedefli sunucu düzeltmesi:

1. **Agent SSE `epoch` + `oldest_id` El Sıkışması ([src/admin/agent.rs](file:///home/efe/projeler/mini_harness/src/admin/agent.rs), [src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs)):**
   - Sunucu her açılışta random `epoch: String` üretir; `/api/agent/stream` ilk olay olarak `event: hello` (`{ epoch, oldest_id }`) gönderir.
   - İstemcinin `Last-Event-ID`'si farklı `epoch`tan geliyorsa veya `last_id < oldest_id - 1` ise `event: reset` + tam replay gönderilir (restart sonrası olay atlama bug'ı kapanır).
2. **Fleet SSE (`/api/events`) Sıralama & Lag ([src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs)):**
   - `subscribe_events()` çağrısı HTTP başlıkları yazılmadan **önceye** alınır.
   - `RecvError::Lagged(_)` durumunda bağlantı düşürülmez, `event: resync` gönderilir.
3. **Tek Seferlik Secret Sızıntısını Kapatma (`POST /api/secrets/:claim_id/claim`):**
   - `emit_secret` tüm SSE abonelerine (Web + TUI) düz secret yayınlamak yerine kısa ömürlü (60sn) tek kullanımlık `claim_id` üretir; SSE'de yalnız `{ claim_id, token_id, name, role }` yayınlanır.
   - İstemci `POST /api/secrets/:claim_id/claim` ile secret'ı tek seferde çeker ve sunucu anında siler (TTL sonunda/reset'te otomatik temizlenir).
4. **Ayrı Akış Semaphore'u + `503` ([src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs)):**
   - Uzun ömürlü SSE/WS bağlantıları için kısa ömürlü REST havuzundan ayrı semaphore (ve oturum başına üst limit) ayrılır; limit dolunca sessiz drop yerine `503 Service Unavailable` dönülür.
5. *(Opsiyonel — Unix)* **Unix Domain Socket Listener (`--admin-unix-socket <PATH>`):**
   - `serve_admin` kabul döngüsü `TcpListener` yanında `UnixListener` (`0600` izin) destekler; aynı makinede port açmadan `admin-tui --unix-socket` ile bağlanılır.

---

## 4. `reqwest` Tabanlı HTTP + SSE İstemcisi (`src/admin_client.rs`)

- **İstemci Kurulumu:** `reqwest::Client::builder()` ile rustls (webpki-roots), isteğe bağlı özel CA (`Certificate::from_pem`), `--tls-insecure`, `--unix-socket` (`unix_socket(path)`), 15sn REST timeout ve varsayılan `Authorization: Bearer <token>` + isteğe bağlı `Host` başlığı.
  - `AdminClientConfig` manuel `fmt::Debug` ile token'ı `[REDACTED]` basar.
- **Preflight (`GET /api/session`):** Raw mode / alt-screen'e geçmeden çalışır; `authenticated: false` veya `403 Host` hatasında terminal bozulmadan net hata ile çıkar.
- **SSE Akışları (`/api/events` & `/api/agent/stream`):**
  - `reqwest` streaming yanıtı (`resp.bytes_stream()`) üzerine ince (~45 satır) bir SSE satır/çerçeve okuyucu (`event:`, `id:`, `retry:`, çok satırlı `data:`, `: ping`). HTTP/1.1, HTTP/2, chunked transfer encoding ve TLS tamamen `reqwest` tarafından yönetilir.
  - 45 saniyelik idle watchdog (`3 × 15s` sunucu `: ping` aralığı) + `backoff_delay(attempt)` ile yeniden bağlanma.
  - `/api/events` bağlantısı/olaylarında 120ms debounce + `Overview`/`Connections` sekmesinde 5sn'lik hafif metrik yenilemesi (`rtt_ms`, `connected_secs`, `active_tasks`, `acp.active`).
  - `/api/agent/stream` yeniden bağlantısında `Last-Event-ID` + `GET /api/agent/config` eşitlenir; `event: hello` epoch kontrolüyle gerekirse konsol sıfırlanıp tam replay alınır.

---

## 5. Admin TUI Mimarisi, Ekranlar & Modallar (`src/admin_tui/`)

### 5.1 Modül Yapısı (TTY Olmadan %100 Test Edilebilir)

```text
src/admin_tui/
├── mod.rs        # TerminalGuard, tokio::select! döngüsü, async effect yürütücü
├── state.rs      # Saf AdminTuiState + AdminMsg -> Vec<AdminEffect> reducer
├── console.rs    # Yeniden kullanılabilir AgentConsoleView (Agent + Faz 2 Worker Prompt ortak)
├── picker.rs     # Saf AdminPickerState (catalog + live merge + ←/→ per-model reasoning)
├── clipboard.rs  # OSC-52 kopyalama (base64 crate + $TMUX passthrough)
└── render.rs     # Saf ratatui Frame çizimi (TestBackend uyumlu)
```

### 5.2 Ekran Düzeni & Sekmeler

**Üst Başlık (3 satır):**
`mini_harness admin` | sunucu adresi / socket + TLS rozeti | `Fleet: ●` / `Agent: ●` canlı durum | sekme çubuğu:
`[1] Overview  [2] Connections (W/C)  [3] Tokens (N)  [4] Agent [●/!]` *(Faz 2 ile `[5] Worker` dinamik görünür)*

| Sekme | İçerik & Kısayollar |
|---|---|
| **`[1] Overview`** | KPI kartları (`Workers`, `Clients`, `Controllers`, `Tokens active/frozen/revoked`, `ACP Capacity` `Gauge`), `Server Main Agent` durum bandı (`Enter` -> `[4] Agent`), altta `Live Connections` + `Active Tokens` özeti. `[r]` yenile. |
| **`[2] Connections`** | Tür filtresi (`All \| Workers \| Clients \| Ctl`, `f`/`Tab`) + `/` canlı arama. Tablo: `#ID`, `Label/Worker`, `Kind/Backend`, `Token`, `OS/Arch · Perm`, `Tags`, `Status`, `RTT`, `Tasks`, `Uptime`. Detay paneli (`w >= 110` veya `[i]`). `[d]`/`[x]` Disconnect (onay modalı). *(Faz 2: worker satırında `[p]` Prompt, `[s]` Shell.)* |
| **`[3] Tokens`** | Kaynak filtresi (`All \| Managed \| CLI`). Tablo: `Name/ID`, `Role/Source`, `Status`, `Used By`, `Last Used/Peer`, `Created`. `[c]`/`[n]` Yeni Token, `[f]` Freeze/Unfreeze, `[x]`/`[Del]` Revoke (`cli:*` için kilitli). |
| **`[4] Agent`** | Üst bar: `Backend · Model · Reasoning` + canlı busy sayacı + bekleyen onay rozeti (`[a]`). Ortada `AgentConsoleView` (`wrap_single_line`, `follow_tail`, `unseen_new_lines`, `[t]` thought toggle, `[v]` tool detay genişletme). Altta grapheme-safe composer (`↑/↓` geçmiş, `Enter` gönder, `Ctrl+P` model+reasoning seçici, `Ctrl+R` reset, `Ctrl+C` meşgulse iptal / boştaysa çıkış). |

### 5.3 Öncelik Sıralı Modallar
1. **`OneTimeSecretModal`**: `POST /api/tokens` yanıtı veya tek seferlik `POST /api/secrets/:claim_id/claim` sonucu açılır. `[c]`/`[y]` OSC-52 ile kopyalar; kapanınca `secret.clear()` ile bellekten silinir.
2. **`ApprovalModal`**: Yeni `pending_approvals` kaydında otomatik açılır (`[a]` ile geri çağrılır). `[y]`/`[Enter]` Approve, `[n]` Deny, `[Esc]` reddetmeden küçült.
3. **`ModelPickerModal`**: Mevcut TUI `ModelPicker` ergonomisi (`Tab`/`Shift+Tab` backend, `↑/↓` model, `←/→` o `(backend, model)` için geçerli `reasoning_levels`, `Enter` onayla).
4. **`CreateTokenModal`**: `Name` (`[A-Za-z0-9 ._-]{1,64}`) + `Role` (`worker | client | ctl`).
5. **`ConfirmActionModal`**: Disconnect / Freeze / Revoke / Agent Reset (geri alınamazlarda kırmızı + büyük `Y` onayı).
6. **`HelpModal`**: `?` / `F1`.

**Fare & Responsive:** `[m]` mouse capture aç/kapa (kopyala-yapıştır için); `w >= 110`, `80 <= w < 110`, `w < 80 || h < 18` sıfır-panik yerleşim.

---

## 6. Faz 2 İleriye Uyumlu Mimari (Doğrudan Worker Prompt & Shell)

Hem **Admin TUI** hem **Vue 3 Admin Web Paneli** aynı REST/SSE/WS kontratını paylaşır.

### 6.1 Sunucu Çekirdeği Refactor (`src/fleet/server.rs`)
1. **`FleetState::start_prompt` + `TaskHandle`:** `handle_ctl_prompt` ([src/fleet/server.rs](file:///home/efe/projeler/mini_harness/src/fleet/server.rs)) ikiye bölünür:
   - `FleetState::start_prompt(req, owner: TaskOwner) -> Result<TaskHandle>` (`TaskHandle { task_id, events: mpsc::Receiver<Value>, done: oneshot::Receiver<Value> }`).
   - Ctl yolu `fleet/event` ileten ince bir sarmalayıcı olur; Admin yolu `AdminWorkerManager` içinde halka buffer + broadcast pompası çalıştırır.
2. **`TaskOwner` Sahipliği & İptal Güvenliği:**
   - `TaskEntry.ctl_conn_id: u64` -> `owner: TaskOwner { Ctl(u64), Admin(u64) }`.
   - Bağlantı kopunca yapılan temizlik **yalnızca `TaskOwner::Ctl(conn_id)` görevlerini** iptal eder (`Connection: close` yüzünden Admin görevi iptal olmaz).
   - `handle_ctl_cancel` içine sahiplik kontrolü eklenir.
3. **Protokol Geriye Uyumluluğu:**
   - `FLEET_PROTO_VERSION` **artırılmaz**.
   - `WorkerCaps`'e eklenen `exec_stream`, `shell_pty`, `sessions` alanları ve `RunTaskParams.session_id` kesinlikle `#[serde(default)]` alır.

### 6.2 Faz 2a — Doğrudan Worker Prompt & Streaming Exec (REST + SSE)
- **Worker Başına Tek Normalize Akış (`GET /api/workers/:id/stream`):**
  - Zarf: `WorkerStreamEvent { epoch, seq, kind: Prompt{task_id, event} | TaskDone | ExecOut{exec_id, stream, b64} | ExecExit | Gap{dropped} }`.
  - `Prompt` olayları Admin Agent ile aynı `kind` şemasına normalize edilir -> TUI `AgentConsoleView` ve Web konsolu **tek reducer ve tek UI bileşeni** kullanır.
  - TUI ve Web yalnızca aktif/odaktaki worker'ın akışına abone olur.
- **Uçlar:** `GET /api/workers/:id/config`, `POST /api/workers/:id/{prompt,cancel,exec}`, `GET /api/workers/:id/stream`.
- **Çok Turlu Worker Oturumu (`caps.sessions`):** Worker tarafında `session_id` anahtarlı, idle TTL'li ve üst limitli ACP oturum havuzu eklenir.
- **Akış Kontrolü (Heartbeat Koruması):** 16 KiB parçalama + ~20ms birleştirme, exec için sınırlı buffer + `Gap{dropped}`.

### 6.3 Faz 2b — İnteraktif PTY Shell (`tokio-tungstenite` + SSH-Tarzı TUI Passthrough)
- **Cross-Site WebSocket Hijacking Koruması:**
  - CSRF korumalı `POST /api/workers/:id/shell/ticket` -> 30sn tek kullanımlık ticket -> `GET /api/workers/:id/shell?ticket=...` + upgrade sırasında **zorunlu birebir `Origin` eşleşmesi** (TUI Bearer kullanır).
- **`tokio-tungstenite` ile WebSocket (Sunucu + TUI İstemci):**
  - Elle RFC 6455/SHA-1/masking yazmak yerine standart `tokio-tungstenite` (`accept_hdr_async` + `connect_async` / `client_async_tls_with_config`) kullanılır; 64 KiB frame limiti, binary frame = PTY çıktısı, text JSON frame = kontrol (`resize`, `close`, `ack`).
- **Kredi Pencereli Akış:** Shell için 256 KiB kredi penceresi (`worker/shell_output` <-> `worker/shell_ack { bytes }`).
- **TUI'de SSH-Tarzı Passthrough Modu:** Shell açıldığında TUI alt-screen'den çıkar, terminali raw moda alır, WS byte'larını doğrudan aktarır ve **`Ctrl-]`** ile anında Admin TUI'ye geri döner (`vt100` emülatörü gömmeye gerek yok). Web tarafında `xterm.js` (CSP `style-src` nonce ve bundle boyutu kontrol edilerek).
- **Worker Tarafı PTY + `bwrap` Güvenliği (`feature = "shell-pty"`):**
  - Ayrı `--allow-remote-shell` opt-in bayrağı (tek başına `AutoAll` yetmez; kontrol worker'da zorunlu) + `ConnEvent` audit olayı.
  - `bwrap` PTY slave üzerinde `pre_exec` içinde `setsid` + `TIOCSCTTY` ile oturum lideri olarak başlatılır (**`--new-session` eklenmez**, `--unshare-pid` + `--die-with-parent` kalır). Kapanışta process grubu kill + idle timeout + worker başına shell limiti.

---

## 7. Uygulama Sırası & İş Paketleri

### Faz 1 (Admin TUI — İlk Uygulama Paketi)
| Adım | İş Paketi | Etkilenecek / Oluşturulacak Dosyalar |
|---|---|---|
| **1.1** | Ortak wire DTO'lar (`admin_proto.rs`) + sunucunun doğrudan bunları serialize etmesi + optional `reqwest`/`base64` eklenmesi | Yeni: `src/admin_proto.rs`; Güncelle: [Cargo.toml](file:///home/efe/projeler/mini_harness/Cargo.toml), [src/lib.rs](file:///home/efe/projeler/mini_harness/src/lib.rs), [src/fleet/registry.rs](file:///home/efe/projeler/mini_harness/src/fleet/registry.rs), [src/fleet/tokens.rs](file:///home/efe/projeler/mini_harness/src/fleet/tokens.rs), [src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs), [src/admin/agent.rs](file:///home/efe/projeler/mini_harness/src/admin/agent.rs) |
| **1.2** | Sunucu SSE/güvenlik düzeltmeleri (`event: hello`/`reset`, `/api/events` sırası + `resync`, `POST /api/secrets/:id/claim`, ayrı stream semaphore + `503`) + isteğe bağlı Unix socket listener | Güncelle: [src/admin/agent.rs](file:///home/efe/projeler/mini_harness/src/admin/agent.rs), [src/admin/api.rs](file:///home/efe/projeler/mini_harness/src/admin/api.rs), [web/src/stores/agent.ts](file:///home/efe/projeler/mini_harness/web/src/stores/agent.ts) (+ web build) |
| **1.3** | `reqwest` tabanlı HTTP + SSE + Unix Socket istemcisi + SSE parser unit testleri | Yeni: `src/admin_client.rs` |
| **1.4** | Saf reducer state, `AgentConsoleView`, `AdminPickerState` (`←/→` reasoning) ve OSC-52 clipboard (`base64`) | Yeni: `src/admin_tui/{state.rs, console.rs, picker.rs, clipboard.rs}` |
| **1.5** | `ratatui` ekran/modal çizimi + ana event loop + `TestBackend` snapshot testleri | Yeni: `src/admin_tui/{render.rs, mod.rs}` |
| **1.6** | `mini_harness admin-tui` (alias `admin`) CLI alt komutu, `--unix-socket`/`--token-file`/`--host`/`--insecure-http` & preflight | Güncelle: [src/main.rs](file:///home/efe/projeler/mini_harness/src/main.rs), [Cargo.toml](file:///home/efe/projeler/mini_harness/Cargo.toml) |
| **1.7** | E2E entegrasyon testleri (HTTP, TLS, Unix Socket) & tam Cargo feature matrisi doğrulaması | Yeni: `tests/admin_tui_client_e2e.rs` |

### Faz 2 (Sonraki Paketler — Sıralı)
- **Faz 2a:** `FleetState::start_prompt` + `TaskOwner` + cancel sahiplik kontrolü + `#[serde(default)]` caps + `AdminWorkerManager` + `/api/workers/:id/{config,prompt,cancel,exec,stream}` + streaming exec & akış kontrolü + TUI `[5] Worker` & Vue 3 Worker konsol ekranı.
- **Faz 2b:** `tokio-tungstenite` WS + ticket & `Origin` doğrulaması + `shell-pty` feature (`libc` + `bwrap` PTY + `--allow-remote-shell` + kredi penceresi) + TUI `Ctrl-]` passthrough shell + Web `xterm.js`.

---

## 8. Doğrulama & Test Planı (Faz 1)

1. **DTO Round-Trip & Saf Reducer Testleri (`admin_proto.rs`, `state.rs`, `console.rs`, `picker.rs`):**
   - Sunucu `Serialize` -> İstemci `Deserialize` uyumluluğu, bilinmeyen `kind` -> `Unknown`.
   - `event: hello` epoch değişimi / ring boşluğunda `reset`, tek seferlik secret claim, `←/→` per-model reasoning.
2. **`TestBackend` Layout & Modal Testleri (`render.rs`):**
   - 4 sekme + 6 modal, `120x40`, `80x24`, `48x16` boyutlarında sıfır panik ve öncelik doğrulaması.
3. **SSE Parser & İstemci Testleri (`admin_client.rs`):**
   - Çok satırlı `data:`, `: ping` watchdog, `Last-Event-ID`, `401/403/409/429/503` hata ayrıştırma.
4. **E2E Testleri (`tests/admin_tui_client_e2e.rs`):**
   - Gerçek `serve_admin_with_listener` (HTTP, TLS ve Unix Socket): preflight, token yaşam döngüsü + worker disconnect, `/api/events`, `/api/agent/stream` + restart/epoch + `reset()`, approval, tek seferlik secret claim.
5. **7-Varyantlı Cargo Feature Matrisi & Web Build:**
   - `cargo clippy --offline -- -D warnings` (`full`, `--all-features`, `worker`, `client`, `worker,client`, `server`, `tui`).
   - `cargo test --offline` (mevcut 187 test + yeni testler) + `(cd web && bun run typecheck && bun run build)`.
   - `worker` slim binary'de `ratatui`/`crossterm`/`reqwest` yok; `tui` binary'de `rcgen`/HTML yok.

---

## 9. Onaylanan Kararlar

1. **Unix domain socket (`--admin-unix-socket` / `--unix-socket`):** Onaylandı — Faz 1'de TCP (`http://`/`https://`) yanına doğrudan dahil edilecek.
2. **Tek seferlik secret claim (`POST /api/secrets/:claim_id/claim`):** Onaylandı — Faz 1'de hem TUI hem Web UI için geçilecek.
3. **Sıralama:** Onaylandı — **Faz 1 (Admin TUI) → Faz 2a (Worker Prompt + Streaming Exec) → Faz 2b (WS + PTY Shell)** sırasıyla uygulanacak.
4. **Bağımlılık politikası:** Onaylandı — HTTP/TLS (`reqwest`), Base64 (`base64`), WebSocket (`tokio-tungstenite`) ve PTY (`libc`) için feature-gated `optional = true` standart crate'ler kullanılacak; slim `worker` binary'si temiz kalacak.
