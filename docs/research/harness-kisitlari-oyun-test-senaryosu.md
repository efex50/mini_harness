> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# `mini_harness` Kısıtları ve "Uzaktan Oyun Geliştirme + Görsel Test" Senaryosu Analizi

- **Tarih:** 2026-12-12
- **İlgili Fikir:** [roblox-stud-oyun-test-ortami.md](../../todo/fikir/roblox-stud-oyun-test-ortami.md) (`ONAYSIZ BAŞLAMA`)
- **Kapsam:** `mini_harness` kod tabanının bugünkü yetenekleri ile rootless Podman + headless GPU compositor (`/dev/dri`) + video kaydı + girdi enjeksiyonu + uzak masaüstü üzerinden insan-only Roblox girişi gerektiren senaryo arasındaki farklar ve kısıtlar.

---

## 1. Konteyner Çalıştırma (`container_run` & `PodmanLimits`)

`mini_harness`, ajanlara `container_run` MCP aracı (`crates/harness-agent/src/tools/container.rs:21-46`) üzerinden rootless Podman çalıştırma yeteneği sunar. Çekirdek yürütücü `crates/harness-core/src/tools/container.rs` içindedir ve tüm Podman bayraklarını sabit bir liste olarak kurar (`crates/harness-core/src/tools/container.rs:345-395`).

### Mevcut Politika ve Limitler
- **Proje Politikası (`PodmanPolicy`):** `crates/harness-core/src/net_policy.rs:68-73` (`Off`, `Ask`, `On`). `Ask` modunda her çağrı insan onayına gider (`crates/harness-agent/src/tools/container.rs:127-152`).
- **Kaynak Limitleri (`PodmanLimits`):** `crates/harness-core/src/net_policy.rs:17-24, 143-163`:
  - `PODMAN_MAX_MEMORY_MB = 2048` (2 GiB)
  - `PODMAN_MAX_CPUS = 2.0`
  - `PODMAN_MAX_PIDS = 512`
  - `PODMAN_MAX_TIMEOUT_SECS = 1800` (30 dk; varsayılan `DEFAULT_TIMEOUT_SECS = 300` — `crates/harness-core/src/tools/container.rs:29`)
  - `allowed_registries`: varsayılan `["docker.io", "ghcr.io", "quay.io"]` (en fazla 16 kayıt defteri).
- **Güvenlik ve İzolasyon Bayrakları (`crates/harness-core/src/tools/container.rs:345-395`):**
  - `--rm` (tek seferlik / throwaway konteyner; arka plan/daemon konteyner yok)
  - `--cap-drop=ALL`, `--security-opt=no-new-privileges`, `--userns=keep-id`, `--read-only`
  - `--tmpfs /tmp:rw,nosuid,nodev,size=512m`
  - `--ipc=private`, `--uts=private`, `--cgroupns=private`, `--no-hosts`, `--http-proxy=false`
  - Yalnızca `/workspace` (`rw`) bağlanır; `.git` ve `.mini_harness` maskelenir (`MASKED_PATHS`, `crates/harness-core/src/tools/container.rs:34`).
  - Çıktı sınırı: `OUTPUT_MAX_BYTES = 1 MiB` (`crates/harness-core/src/tools/container.rs:28`).

### Oyun / GPU Senaryosu Açısından Kısıtlar
- **`/dev/dri` ve GPU:** `--device` bayrağı desteklenmez ve `ContainerRunRequest` (`#[serde(deny_unknown_fields)]`, `crates/harness-core/src/tools/container.rs:40-55`) hiçbir ekstra Podman bayrağına izin vermez.
- **Kalıcı Volume:** Named volume veya `/workspace` dışı kalıcı bind mount yoktur (Roblox giriş oturumunun saklanması için ayrı kalıcı volume gerekir).
- **Uzun Ömürlü / Daemon Konteyner:** `--rm` ve `timeout_secs` (maks 1800 sn) nedeniyle sürekli çalışan bir masaüstü/compositor oturumu `container_run` ile tutulamaz.
- **Ağ:** `want_net: true` olsa bile `NetMode::None` ise `--network=none` ve `--pull=never` uygulanır (`crates/harness-core/src/tools/container.rs:340-343`).

---

## 2. `browser` Aracı Deseni ve `desktop` Aracı İçin Model

`browser` aracı (`crates/harness-agent/src/tools/browser.rs`, `crates/harness-core/src/tools/browser.rs`, `contrib/browser/`), uzun ömürlü bir konteyner oturumunun `mini_harness` içinde nasıl güvenli yönetildiğini gösteren mevcut referans mimaridir:

- **İmaj Sabitleme (Digest Pinning):** `MINI_HARNESS_BROWSER_IMAGE` ortam değişkeni `localhost/mini-harness-browser@sha256:...` biçiminde digest-pinned referans bekler (`crates/harness-agent/src/tools/browser.rs:20-22, 53-61`).
- **Yetki İsteme (`scope_request`):** Her çağrı `scope_request(kind="browser", reason=...)` ile alınmış bir oturum izni gerektirir (`crates/harness-agent/src/tools/browser.rs:3-5`).
- **Oturum Yaşam Döngüsü:** `BrowserSlot` (`crates/harness-agent/src/tools/browser.rs:64-68`) oturum boyunca konteyneri açık tutar; NDJSON protokolü (`stdin`/`stdout`) üzerinden haberleşir (`crates/harness-core/src/tools/browser.rs:1-11`).
  - `BROWSER_CALL_TIMEOUT = 30s`, `BROWSER_IDLE_TIMEOUT = 300s`, `BROWSER_MAX_AGE = 900s` (`crates/harness-core/src/tools/browser.rs:28-30`).
- **Ekran Görüntüsü ve `record_clip` Mekaniği:**
  - `record_clip` parametreleri: `seconds` (1..=10), `fps` (1..=2) (`crates/harness-agent/src/tools/browser.rs:41-42`).
  - Çıktı doğrudan video (`.mp4`) değil, `BrowserOutput { text, images: Vec<(String, Vec<u8>)> }` içinde en fazla `MAX_IMAGES = 20` kare, kare başına `IMAGE_MAX_BYTES = 1 MiB` ve satır başına `LINE_MAX_BYTES = 8 MiB` sınırıyla döner (`crates/harness-core/src/tools/browser.rs:31-33, 87-91`).

### `desktop` Aracına Yansıması
- `desktop` aracı `browser` desenini (`MINI_HARNESS_DESKTOP_IMAGE` digest pinning, `scope_request(kind="desktop")`, `DesktopSlot` + NDJSON protokolü) birebir izleyebilir.
- Ancak oyun testi için `record_clip` (1–2 fps kare dizisi) yetersizdir; 30–60 fps sesli `.mp4` kaydı üretip modele video dosyası/medya bloğu olarak iletmek gerekir. Ayrıca `build_browser_podman_argv` (`crates/harness-core/src/tools/browser.rs:95`) gibi sabit bir `build_desktop_podman_argv` içine kontrollü olarak `--device /dev/dri/renderD128` ve insan-only oturum volume'u eklenmelidir.

---

## 3. Ajanlar İçin Sandbox ve Oturum Limitleri

- **`bwrap` Shell Sandbox'ı (Canlı Doğrulananlar Dahil):**
  - `bwrap` içinde `HOME` çalışma alanına (workspace) yönlendirildiği için `cargo`/`rustup` başarısız olur (`bug/060-bug-sandbox-home-redirect-breaks-rust-toolchain-bind.md`).
  - Workspace içindeki `.env` dosyası okunabilir durumdadır (`bug/061-bug-sandbox-workspace-secret-files-readable.md`).
  - Varsayılan ağ politikası `net=off`, `/run` eksik olduğu için sandbox içinden `podman` kullanılamaz ve `/dev/dri` sandbox içinde mevcut değildir.
- **Kapsam & Dış Erişim:** `WorkspaceGuard` / `ScopeSet` dosya erişimini çalışma alanıyla sınırlar; `allow_outside_workspace` kapalıyken dış yollar reddedilir, `<data>/accounts` ise `allow_outside == true` olsa bile **hard-deny**'dır (`AGENTS.md` §3).
- **ACP Oturum Limitleri:**
  - Süreç başına oturum sınırı `session_cap`: `claude`, `opencode` ve `agy` için varsayılan `5`, `custom` için `1` (`crates/harness-agent/src/settings.rs:264, 345-347`, `crates/harness-agent/src/acp/mod.rs:267`).
  - Sunucu genelinde eşzamanlı ACP sınırı: `max_acp = 8`, görev başına `max_acp_per_task = 4` (`crates/harness-core/src/fleet/proto.rs:233-234`, `crates/server/src/server_settings.rs:62`).
  - `subagent` MCP aracı ebeveyn harness sürecinde (`mcp-proxy` → local bridge) çalışır; bu sayede diğer hesaplara erişebilir, ancak `cache_robin` ebeveyn yakınlığı (parent affinity) alt ajanları ebeveyn hesabına sabitleyebilmektedir.

---

## 4. Uzak Masaüstü (`crates/server/src/admin/rdp.rs`)

- `crates/server/src/admin/rdp.rs:1-34` yalnızca yerel loopback `guacd` (`127.0.0.1:4822`) üzerinden **RDP** (`RDP_PORT = 3389`) bağlantısı kurar.
- Dosyada `vnc` desteği yoktur (`crates/server/src/admin/rdp.rs` içinde `vnc` araması 0 eşleşme).
- **Konteyner içi VNC'ye (`wayvnc`) ulaşmak için gerekenler:**
  1. `rdp.rs` (veya yeni bir `vnc` uç noktası) içinde Guacamole `select` aşamasında `"vnc"` protokolü ve konteynerin loopback'e yayınladığı VNC portu desteklenmelidir.
  2. `desktop` konteyneri yalnızca `127.0.0.1:<ephemeral_port>` üzerinden VNC sunucusu (`wayvnc`) açmalı, şifre/kimlik bilgisi ajanlara hiç gösterilmeden yalnızca Admin Web UI üzerinden insana sunulmalıdır.

---

## 5. Sırlar (Roblox Open Cloud API Anahtarı & Giriş Oturumu)

`mini_harness` içindeki `accounts/` izolasyon modeli (`AGENTS.md` §3) referans alınmalıdır:
- **Roblox Open Cloud API Anahtarı:** Çalışma alanındaki `.env` dosyasında **tutulmamalıdır** (`bug/061` nedeniyle ajanlar `.env`'i okuyabilir). Anahtar yalnızca sunucu tarafında (`<data>/accounts` benzeri hard-deny + `bwrap --tmpfs` ile maskelenmiş bir dizinde veya sunucu/yayın betiği ortamında) saklanmalı; yayınlama işi ajanların doğrudan anahtarı görmediği bir sunucu/CLI kancasıyla yapılmalıdır.
- **Roblox Giriş Oturumu (Stud / Wine / Prefix):** Ajanların `/workspace` üzerinden erişemeyeceği ayrı bir kalıcı Podman volume'unda tutulmalı; `desktop` konteynerine yalnızca bu özel oturumda bağlanmalı ve giriş işlemi yalnız insan tarafından uzak masaüstü üzerinden yapılmalıdır.

---

## 6. Özet Matris: Bugün Mümkün / Küçük Değişiklik / Yeni Bileşen / Tasarım Gereği Engelli

| Özellik / Gereksinim | Durum | Açıklama / Kod Referansı |
|---|---|---|
| Rojo, Luau testleri (Lune), Statik analiz | **Bugün Mümkün** | Linux üzerinde çalışır; `container_run` ile `/workspace` içinde çalıştırılabilir (`crates/harness-core/src/tools/container.rs`). |
| `scope_request` + digest-pinned konteyner oturumu | **Bugün Mümkün (Desen Mevcut)** | `browser` aracı (`crates/harness-agent/src/tools/browser.rs`) birebir referans sağlar. |
| `rdp.rs` üzerinden VNC (`wayvnc`) bağlantısı | **Küçük Değişiklik** | `crates/server/src/admin/rdp.rs` şu an yalnızca `rdp` (`3389`) destekliyor; `vnc` protokolü ve loopback port yönlendirmesi eklenmeli. |
| `/dev/dri` GPU geçişi & kalıcı oturum volume'u | **Yeni Bileşen (`desktop`)** | `container_run` sabit bayrak listesi `--device` ve kalıcı volume'a izin vermez (`crates/harness-core/src/tools/container.rs:345-395`). `contrib/desktop` + `desktop` MCP aracı gerekir. |
| 30–60 fps sesli `.mp4` video kaydı → modele iletim | **Yeni Bileşen** | Mevcut `browser record_clip` en fazla 2 fps / 20 JPEG-PNG kare döndürür (`crates/harness-core/src/tools/browser.rs:32-33`). |
| Ajanın `bwrap` içinden `podman` veya `/dev/dri` kullanması | **Tasarım Gereği Engelli** | `bwrap` içinde `/run` ve `/dev/dri` yoktur; `podman` yalnızca host üzerindeki MCP araçları (`container_run`, `browser`) aracılığıyla çalıştırılır. |
| Ajanların Roblox API anahtarı / giriş oturumunu görmesi | **Tasarım Gereği Engelli** | Sır hijyeni ve insan-only kimlik doğrulama kuralları gereği ajanlardan tamamen izole edilmelidir (`AGENTS.md` §3). |
