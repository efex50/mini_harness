# Uzak Masaüstü & PTY: RDP/VNC + RustDesk Desteği — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-16

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam / Bugünkü Durum

- Eski R1–R12 uzak masaüstü yönü (`56b408a`, port forward / noVNC / RDP / guacamole) Web UI ile birlikte kaldırıldı (`a6594c5`, kaynak `web` dalında). Ayrı bir todo dosyası kalmamıştı; bu dosya onun yerini alır.
- Kalan altyapı:
  - `fleet forward`: worker'da `127.0.0.1:<port>` TCP tüneli (`worker --allow-port-forward`, `crates/worker/src/fleet/worker/tunnel.rs`).
  - `crates/worker/src/desktop_consent.rs`: R4 rıza/gösterge/bildirim kancası (`--desktop-consent-cmd`, `MH_*` env, KVKK politikası). Masaüstü portları `DESKTOP_PORTS = [5900, 3389]` (`harness-core/src/fleet/proto.rs`).
  - `crates/worker/src/fleet/pty.rs`: etkileşimli PTY shell (feature `shell-pty`, bwrap, fail-closed).

## RustDesk Neden RDP'den Daha Etkili Olabilir

- Tek araçla Windows/macOS/Linux (Wayland dahil, kısmi) + Android; RDP Linux'ta zayıf, VNC yavaş.
- Kendi NAT geçişi + relay: worker'a port açmak/tünel kurmak gerekmeyebilir.
- Self-host edilebilir sunucular (`hbbs` ID/rendezvous, `hbbr` relay) → efeserver'da çalışır, üçüncü tarafa bağımlılık yok.
- Daha iyi codec (VP9/AV1/H.264), dosya aktarımı, pano, ses.
- Lisans AGPL-3.0: kodu **linklemeden**, ayrı ikili/servis olarak yönetmek gerekir.

## Tasarım Notları (Yalnızca Onay Sonrası)

- [ ] **Self-host:** `hbbs`/`hbbr` efeserver'da (sistemd user servisi veya podman); anahtar çifti sunucu sırrı sayılır (`redact_secrets`, audit'e girmez).
- [ ] **Worker entegrasyonu:** worker RustDesk istemcisini yönetir (kurulu mu, ID'si, servis durumu); `inventory` RustDesk ID'sini raporlar. Kurulum/servis açma insan onaylı.
- [ ] **Oturum akışı:** Admin (Telegram private DM / Neovim) `desktop open <worker>` ister → worker `desktop_consent` kancasıyla yerel rıza alır → tek kullanımlık parola üretir (`rustdesk --password` benzeri) → parola yalnızca isteyen insana, tek seferlik gösterilir; asla audit/SSE/history/LLM'e girmez → oturum bitince parola döndürülür.
- [ ] **Alternatif yol:** RustDesk doğrudan IP modu + `fleet forward` tüneli (rendezvous sunucusu olmadan); `DESKTOP_PORTS`'a RustDesk portları (21118 vb.) eklenip aynı rıza kancasına bağlanır.
- [ ] **LLM sınırı:** Main Agent/subagent'lar masaüstü oturumu açamaz ve parola göremez (insan-only, provision gibi); ileride ajan masaüstü kontrolü gerekiyorsa ayrı `desktop` MCP aracı (bkz. `roblox-stud-oyun-test-ortami.md`).
- [ ] **RDP/VNC:** mevcut `fleet forward` + rıza kancası yolu yedek olarak kalır; noVNC/guacamole web köprüsü geri getirilmez (Web UI yok).
- [ ] **PTY:** etkileşimli shell'i Neovim/CLI'dan `fleet shell <worker>` olarak sun; uzun ömürlü oturum (tmux benzeri yeniden bağlanma), aynı rıza/audit akışı.

## `rustdesk-worker` (`crates/worker-desktop`): Worker + Gömülü RustDesk Sunucu Tarafı

RustDesk'i ayrı program olarak kurmak yerine, worker'ımızın RustDesk sunucu tarafı eklenmiş ayrı bir ikilisi.

- **Lisans:** proje `GPL-3.0-or-later`, RustDesk AGPL-3.0 → GPLv3 §13 birleştirmeye izin verir; `rustdesk-worker` ikilisinin bütünü AGPL olur (ağ üzerinden hizmet verilirse kaynak açık tutulmalı — zaten açık). `worker` ve `worker-lite` RustDesk'e **asla** bağlanmaz; AGPL/ağır kod yalnız bu ayrı ikilide kalır.
- **Seçenekler:**
  1. Tam fork (önerilmez): Flutter UI + vcpkg C bağımlılıkları (libvpx/opus/aom) + platform kodu; upstream hızlı, merge yükü bize kalır.
  2. **Sunucu tarafını kütüphane olarak bağlamak (önerilen):** `scrap` (ekran yakalama), `enigo` (girdi), `hbb_common` (protokol/şifreleme/rendezvous), `src/server` (video/ses/pano). UI yok, bağlanan taraf standart RustDesk istemcisi. RustDesk git tag'ine sabitlenir, fork'ta yalnız ince yama seti.
  3. Kendi masaüstü katmanımız (`scrap` + `enigo` + kendi protokolümüz): en çok emek, RustDesk istemcisi ve NAT geçişi avantajı kaybolur; `scrap`/`enigo` MIT çıkarsa lisans açısından en esnek yol.
- **Kazançlar:** tek ikili, tek kimlik — `worker --pair`, token, `desktop_consent`, audit bizim sistemden; RustDesk'in kalıcı parola/ID yönetimi kapalı, oturum başına sunucunun verdiği tek kullanımlık anahtar. Taşıma: self-host `hbbs`/`hbbr` veya `fleet forward` tüneli.
- **Riskler:** RustDesk sunucu kodu kütüphane olarak tasarlanmamış (global durum, kendi config dosyaları, IPC) → adaptör katmanı gerekir; Wayland yakalama PipeWire portalı ile oturum başına kullanıcı onayı isteyebilir; repo içindeki `scrap`/`enigo` sürümlerinin lisansları ayrıca doğrulanmalı.

### Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] **Keşif:** RustDesk sunucu tarafı ne kadar ayrıştırılabiliyor, kaç yama gerekiyor, `scrap`/`enigo`/`hbb_common` lisansları; sonuç `docs/research/` altına.
- [ ] Keşif olumluysa `crates/worker-desktop` prototipi: worker çekirdeği + RustDesk server servisleri, `desktop_consent` + tek kullanımlık anahtar akışı.
- [ ] Derleme kapısı: `worker`/`worker-lite`'ın RustDesk'e bağımlı olmadığı `cargo tree` ile doğrulanır.
