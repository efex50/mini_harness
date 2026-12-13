# Worker Ayar Profili: Kısıtlamasız VM Worker (root + saf bash + dnf) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir (`ONAYSIZ BAŞLAMA`: tasarım/kodlama için kullanıcının açık onayı gerekir)
- **Tarih:** 2026-12-13 (Main Agent sohbeti, Telegram)

## Bağlam

Kullanıcı sorusu: bir worker izole bir sanal makinede root olarak kurulup, orada bir project manager hiç `ask` tetiklemeden istediğini yapabilir mi?

Bugün onay ve kısıtlar birden fazla katmanda duruyor:
- worker izin modu (`perm=ask`),
- proje `permission.mode` (`auto-all`, `unattended_until`),
- proje escape politikası (`allow_outside_workspace`, `net_policy`, `git_policy`, `podman_policy`, `escape.mode`, grants),
- `bwrap` sandbox (salt-okunur `/usr`/`/var`, user namespace, ptrace),
- secret deny-list (`secret_policy.json`),
- ajanın kendi isteğiyle çağırdığı `ask_human` aracı.

Ghidra / tersine mühendislik gibi işlerde (JDK, `analyzeHeadless`, gdb/ptrace/strace, `dnf install`) bu katmanlar sürekli sürtünme yaratıyor. İzole bir VM'de güvenlik sınırını VM'in kendisine bırakmak daha verimli.

## Kullanıcı kararı (2026-12-13)

- Ayrı bir `worker-lite` tipi icat edilmeyecek. **`worker-lite` kaldırılıp** her worker'a bir **ayar profili** (`settings` benzeri) verilecek.
- Bu profille `bwrap`, ağ, podman gibi kısıtların hepsi kaldırılabilecek ve **saf, kısıtlamasız bash** kullanılabilecek.
- Root worker'da **`dnf` etkileşimi** doğal olarak çalışacak.
- Örnek kullanım: Ghidra kullanan projeler (az güvenlik burada daha iyi iş görür).

## Taslak

Worker başına ayar bloğu; hızlı seçim için hazır profiller (`hardened` varsayılan, `unrestricted-vm`):

| Ayar | Değerler |
|---|---|
| `sandbox` | `bwrap` (varsayılan) \| `none` (doğrudan bash, bwrap/tmpfs maskesi yok) |
| `allow_outside_workspace` | `false` \| `true` (`/opt`, `/etc`, `/usr` …) |
| `network` | `off` \| `ask` \| `on` |
| `podman` | `off` \| `limited` \| `unrestricted` |
| `secret_policy` | `strict` \| `off` |
| `permission_default` | `ask` \| `auto-safe` \| `auto-all` |

**Root ve dnf:**
- `sandbox = none` + root ile `/var/lib/dnf`, `/etc`, `/usr/sbin` doğrudan erişilir; `dnf install -y`, `rpm`, `systemctl` çalışır.
- Etkileşimli prompt'lar (GPG anahtar onayı, gdb, stdin bekleyen araçlar) için shell aracında PTY desteği veya prompt yakalama, ya da etkileşimsiz varsayılanlar (`dnf -y`, `GIT_TERMINAL_PROMPT=0`) + timeout.

**Ajanın kendi `ask_human`'ı:** Profil veya rol yönergesinde otonom karar vermesi açıkça belirtilmeli.

## Güvenlik kuralları (taslak)

- **Worker = tavan:** Proje ayarları worker profilini aşamaz. `efeserver` gibi ana host `hardened` kalır.
- **Kim gevşetebilir:** Profili gevşetmek (`sandbox: none` vb.) yalnız yerel worker config'i + **insan onayıyla** olur. Hiçbir ajan bir worker'ın sandbox'ını kapatamaz. Sunucuya ilk kayıt tek seferlik insan onayı ister ("⚠️ sandbox kapalı, yalnız izole VM için").
- **UI'da görünürlük:** Sunucu, Web, Telegram ve Neovim'de böyle bir worker ayrı bir rozetle görünür (ör. `⚠️ vm-unrestricted`).
- **Sırlar VM'e gitmez:** mini_harness sırları (admin/ctl token'ları, diğer projeler, OAuth/API anahtarları) asla VM'e gönderilmez; VM ele geçirilse bile etki o VM'de kalır.
- **Sunucu tarafı denetimler sürer:** Timeout, iptal/kill ve audit log sunucu tarafında çalışmaya devam eder.

## Açık sorular

- `worker-lite` (ACP'siz hafif ikili) kaldırılırsa hafif/bağımlılıksız kullanım senaryosu (küçük VPS, Raspberry Pi) nasıl korunur? Örn. aynı ikilinin `--no-default-features` derlemesi + profil.
- Profil nerede tutulur ve sunucuya nasıl bildirilir? Worker yerel config + kayıt sırasında beyan + sunucuda insan onayı.
- Root çalışırken `bwrap` / provision tarafında engel var mı (doğrulanacak)?
