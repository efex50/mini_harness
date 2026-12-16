# `mini_harness` ile Middle Manager & Subagent Orkestrasyonu

> Ana kurallar: [`AGENTS.md`](../../AGENTS.md) §2 · Sandbox/backend tuzakları: [backend-tuzaklari.md](backend-tuzaklari.md)

Bu projede dogfooding olarak doğrudan `mini_harness` CLI'ı üzerinden de Middle Manager ve subagent çalıştırılabilir (hızlı referans: `mini_harness -h agent`):

- **Crate Bazlı Kalıcı Sonnet Middle Manager:** Her crate (`harness-core`, `harness-agent`, `worker`, `server`, `client`, `workflow-core`) için ayrı bir kalıcı oturum başlatıp sonraki görevlerde `-r <session_id>` ile **aynı sohbet bağlamından** devam et:
  ```bash
  # İlk görev (oturum ID'sini `mini_harness history` ile al ve sakla)
  CLAUDE_ACP_CMD=/path/to/claude-agent-acp \
  mini_harness --backend claude --model sonnet --cwd /home/efe/projeler/mini_harness \
    --permission auto-all --output-filter clean -p "<crate-scoped prompt>"

  # Aynı crate Middle Manager'ına devam
  CLAUDE_ACP_CMD=/path/to/claude-agent-acp \
  mini_harness --backend claude --model sonnet --cwd /home/efe/projeler/mini_harness \
    --permission auto-all --output-filter clean -r <session_id> -p "<yeni görev>"
  ```
- **Zorunlu Subagent Delegasyonu & Kota Dağıtımı (Kalıcı Kural):**
  - Proje Yöneticisi / Middle Manager oturumları tüm inceleme, tasarım ve kodlamayı tek bir oturumda (tek hesabın 5 saatlik kotasını tüketerek) monolitik olarak yapmaz; işleri `subagent` MCP aracıyla rol bazlı alt ajanlara delege eder: `fast` (hızlı tarama/arama/özet), `designer` (mimari/şartname/prompt/UI tasarımı), `coder` (kodlama ve testler), `advisor` (kıdemli teknik inceleme/ikinci görüş/risk analizi), `research` (yerel web araştırması).
  - Tüm rol çağrıları `role_candidates.json` + kota-ağırlıklı failover (`cache_robin`) üzerinden hesaplar arasında dağıtılır.
  - Sıralı işler için `resume_session` ile mevcut işçi yeniden kullanılır; yalnızca paralel görevler için yeni işçi açılır.
- **Harici CLI `-p` Kuralı (Kalıcı Kural):**
  - Hiçbir yönetici veya ajan kendi inisiyatifiyle shell/bash üzerinden harici ajan CLI'ı `-p` ile (`agy -p`, `claude -p`, `codex -p`, `codex exec`, `mini_harness -p`) çalıştırmaz.
  - Harici CLI `-p` çağrısı **yalnızca** kullanıcı/prompt açıkça istediğinde (ör. "şu ajanı şu komutla dene") yapılır; diğer tüm delegasyonlar `subagent` aracıyla yapılır.
- **İç Subagent Çağrıları (`subagent` MCP aracı):**
  - Middle Manager kendi oturumu içinden `subagent(role="fast"|"coder"|"designer"|"advisor"|"research", prompt="...")` ile işçi başlatıp `wait` / `status` / `cancel` / `message` ile yönetebilir; bir alt ajanın üst düzey teknik danışmana erişmesi için `advisor=true` + `action="advise"` veya doğrudan `role="advisor"` kullanılır.
  - Çalışan arka plan işçisine yön vermek için `subagent(action="message", job_id="...", prompt="...", mode="queue"|"steer"|"interrupt")`: `queue` (varsayılan) tur bitince otomatik işlenir (çoklu mesaj tek turda birleştirilir); `steer` sonraki araç çağrısı sonucuna `<queued_messages>` bloğu olarak enjekte edilir; `interrupt` çalışan turu iptal edip aynı oturumda (`session/load`/resume) mesajla devam eder (boşta ise kuyruğa alır). `status` çıktısı `queued=N` gösterir. `subagent` ayrıca opt-in `inbox(action="peek"|"read")` aracıyla çalışan ajanın bekleyen kuyruk/steer mesajlarını okumasına izin verir.
  - Paralel subagent'lara **her zaman ayrık dosya kümeleri** ver (aynı dosyada edit çakışmasını önle).
  - Aynı backend'deki paralel subagent'lar havuzdaki ACP sürecini `session_cap` (`5`) sınırına kadar paylaşır.
- **Öğrenilen Sınırlama (Önemli):** `mini_harness` içinden açılan `subagent` varsayılan `auto-read` modundaysa dosya yazma/düzenleme çağrıları reddedilebilir veya onay bekleyip takılabilir; `bwrap` sandbox `$HOME`'u çalışma dizinine yönlendirip host `~/.cargo` ve `~/.rustup`'ı salt-okunur bağlar (`CARGO_HOME` / `RUSTUP_HOME` otomatik ayarlanır, XDG dizinleri `/tmp` tmpfs'ine gider) — çevrimdışı `cargo check`/`cargo test` sandbox içinde çalışır, ancak ağ gerektiren bağımlılık indirmeleri host shell'den yapılmalıdır. Yazma yapan mekanik Haiku görevleri takılırsa dışarıdan paralel `claude -p --model haiku --allowedTools "Read,Edit,Write,Glob,Grep" -- '<prompt>'` ile devam et.
