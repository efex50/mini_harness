# Ajan Mesaj Kuyruğu Revizyonu: Kuyruk + Anında Mesaj + Otomatik Okuma + Bitirmeden Önce Kontrol

- **Durum:** tamamlandı (canlı smoke bekliyor: Telegram `/steer!` ve Neovim steer'i elle denemek)
- **Tarih:** 2026-12-13

## Bağlam (bugünkü durum)

Çalışan bir ajana tur sürerken mesaj iletmenin ortak bir mimarisi yok; her yüzey kendince davranıyor:

- **Main Agent** (`crates/server/src/main_agent/mod.rs` `start_turn`): ajan meşgulse yeni prompt `PromptError::Busy` ile **reddedilir** (Telegram/Admin API kullanıcısı tekrar göndermek zorunda). `schedule.rs` de meşgulse atlar.
- **Neovim UI** (`crates/client/src/nvim_bridge/tab_session.rs`): sekme başına **tek** `pending_prompt` yuvası; yalnız bağlantı/compaction beklerken kullanılıyor, ikinci mesaj öncekinin üstüne yazar. Tur sürerken gönderilen mesaj sıraya değil yeni tura gider.
- **Subagent** (`tools/subagent/exec.rs`): aksiyonlar `run/status/wait/cancel/list/advise/grant/deny`; çalışan bir subagent'a **mesaj gönderme yolu yok** (AGENTS.md `message` aksiyonundan söz ediyor ama uygulanmamış). Yön değiştirmek için cancel + yeniden spawn gerekiyor.
- **Middle Manager / Telegram oturum havuzu** (`telegram/session.rs`): tüm oturumlar meşgulse "please wait" ile reddediyor.

## İstenen (kullanıcı, 2026-12-13)

1. **Kuyruk:** ajan meşgulken gelen mesajlar kaybolmasın/reddedilmesin, sıraya girsin.
2. **Anında mesaj (steer):** kuyruğu beklemeden, çalışan tura hemen mesaj iletilebilsin (yön değiştirme, "dur, şunu da yap").
3. **Otomatik kuyruk okuma:** tur bitince kuyruktaki mesajlar kendiliğinden işlensin (elle tetikleme gerekmesin).
4. **Bitirmeden önce kuyruk kontrolü:** ajan işi bitirip cevabı kapatmadan önce kuyruğu okuyabilsin; bekleyen mesaj varsa aynı bağlamda dikkate alsın.

## Tasarım Taslağı

- **Ortak çekirdek** (`repl-core` veya `harness-agent` içinde sans-IO bir `AgentInbox`): oturum başına sınırlı FIFO (`{id, from, kind: queued|steer, text, ts}`), üst sınırlar (adet + bayt), kalıcılık seçeneği (Main Agent için restart sonrası kaybolmasın).
- **Teslim modları:**
  - `queue` (varsayılan): tur bitince sıradaki mesaj(lar) yeni tur olarak otomatik gönderilir; birden fazlaysa tek tura birleştirilebilir (`[queued 1/3] ...`).
  - `steer` (anında): çalışan tura enjekte edilir. Backend desteğine göre: (a) ACP'de tur içi enjeksiyon yoksa → bir sonraki **araç çağrısı sonucuna** ek olarak (`<queued_messages>` bloğu) iliştirilir; (b) acil durumda `cancel` + mesajla devam (`session/load`/resume korunarak). Hangi backend'in neyi desteklediği tasarımda doğrulanacak (claude-agent-acp, agy, codex-acp, opencode).
- **Ajan tarafı araç:** `inbox(action="peek"|"read")` MCP aracı (harness MCP sunucusunda): ajan iş sırasında ve **bitirmeden önce** kuyruğu okuyabilir. Sistem talimatına "cevabı bitirmeden önce `inbox` kontrol et" eklenir; ayrıca tur sonu kancası: ajan bitirdiğinde kuyrukta mesaj varsa harness otomatik bir devam turu açar (ajan okumayı unutsa bile kayıp olmaz).
- **Subagent:** `subagent(action="message", job_id, prompt, mode="queue"|"steer")` eklenir; Middle Manager çalışan işçiye yön verebilir. `status` çıktısı kuyruk uzunluğunu gösterir.
- **Yüzeyler:**
  - Main Agent: `Busy` yerine kuyruğa al + "sıraya alındı (n)" bildirimi; Telegram'da `/steer <metin>` (veya mesaja yanıtla) anında mod; `/queue` listele/temizle.
  - Neovim: tek yuva yerine kuyruk; gönderirken kuyruk/anında seçimi (ör. `<CR>` kuyruk, `<C-CR>` steer); durum satırında `queued_items` (alan zaten var) gerçek kuyruktan beslenir.
  - Admin SSE / Neovim: kuyruk görünümü.
- **Güvenlik:** kuyruk mesajları kullanıcı girdisi kadar güvenilir — kaynağı (`from`) korunur; subagent/worker çıktısından gelen mesajlar `<data>` içinde verilir; yetkisiz kaynak kuyruğa yazamaz; `redact_secrets` kuyruk loglarında uygulanır; Telegram `Notify` sohbetleri kuyruğa yazamaz. `MainAgentHub::turn` non-reentrant kuralı: kuyruk boşaltma `start_turn` dışından, kilit bırakıldıktan sonra tetiklenir (deadlock yok).

## Kullanıcı Kararları (2026-12-14)

Mevcut durum: Main Agent'ın yarım işi `stash@{0}` (`wip-phase-2b-inbox`, taban `64ca246`, 32 dosya +2176/−206 + yeni `harness-core/src/inbox.rs`, `harness-agent/src/tools/inbox.rs`). Derlenmedi/test edilmedi. İçinde: `AgentInbox` (32 mesaj / 16 KB / 64 KB, yetki + `redact_secrets`), `inbox(peek|read)` aracı, steer'in araç sonucuna `<queued_messages>` olarak eklenmesi, tur sonu kancası, Main Agent `Busy` yerine kuyruk + schedule, Telegram `/steer` `/queue`, `subagent(action="message")` + broker, Web görünümü *(Web UI sonradan kaldırıldı; stash tarihsel not)*. Neovim kısmı yok.

Onaylanan değişiklikler:

1. **"Bitirmeden önce `inbox` kontrol et" talimatı kaldırılır** (`PRE_FINISH_INBOX_DIRECTIVE`): her turda fazladan araç çağrısı/kota demek. Kayıp olmamasını tur sonu kancası + araç sonucuna ekleme sağlar; `inbox` aracı isteğe bağlı kalır.
2. **Birleştirme:** tur sonunda kuyrukta birden fazla mesaj varsa hepsi tek turda gönderilir (`[queued 1/3] …`), mesaj başına ayrı tur açılmaz.
3. **Kalıcılık yalnız Main Agent'ta:** kuyruk diske yazılır, restart sonrası geri yüklenir; subagent ve Neovim kuyrukları bellekte.
4. **Acil steer `/steer!`** (ve `subagent(action="message", mode="interrupt")`): ajan uzun süre araç çağırmıyorsa normal steer bekler; acil modda tur `cancel` edilir, aynı oturumda (`session/load`/resume) mesajla devam edilir.
5. **Uygulama yolu:** stash'e dokunmadan (`git stash` komutları yok) `git diff stash@{0}^1 stash@{0}` + `stash@{0}^3` dosyaları güncel `main` üzerine ayrı dalda `git apply --3way` ile uygulanır; çakışmalar (`acp/callbacks.rs`, `acp/mod.rs`, `subagent/exec.rs`, `admin/main_api.rs`, `main_agent/mod.rs`, `remote.rs`) çözülür, derlenir. Eksikler (Neovim kuyruk + steer tuşu, testler, dokümanlar, 1–4 değişiklikleri) küçük paralel coder'lara ayrık dosyalarla verilir. Bitince stash ve `DURUM_NOTU.md` kullanıcı onayıyla kaldırılır.

## Yapılacaklar / Doğrulama

- [x] Tasarım danışmanlığı (Astra, advisor): backend başına tur-içi enjeksiyon yetenekleri, steer'in araç-sonucu iliştirme vs cancel+resume seçimi, kalıcılık, birleştirme politikası.
- [x] `AgentInbox` çekirdeği + birim testleri (sınırlar, sıra, birleştirme, kalıcılık).
- [x] `inbox` MCP aracı (isteğe bağlı, talimatsız) + tur sonu otomatik devam kancası + çoklu mesaj birleştirme.
- [x] Main Agent kuyruğunun kalıcılığı (restart sonrası geri yükleme).
- [x] Acil steer: Telegram `/steer!`, `subagent mode="interrupt"` (cancel + aynı oturumda devam).
- [x] `subagent(action="message")` + broker yolu (uzak/derin subagent'lar dahil).
- [x] Main Agent: `Busy` reddi yerine kuyruk; Telegram `/steer`, `/queue`; schedule meşgulken kuyruğa.
- [x] Neovim kuyruk + steer tuşu + headless Lua testleri; Admin SSE görünümü.
- [x] Testler: meşgulken 3 mesaj → sırayla işlenir; steer çalışan turda görülür; ajan bitirmeden `inbox` okur; tur sonu kancası okunmamış mesajı kaçırmaz; deadlock yok; yetkisiz kaynak reddi.
- [x] Dokümanlar: `architecture.md`, ilgili crate mimarileri, `mini_harness -h agent`, AGENTS.md'deki `message` aksiyonu açıklaması.

> Not: Mevcut `stash@{0}` (`wip-phase-2b-inbox`) ve `DURUM_NOTU.md` dosyasının kaldırılması kullanıcı onayını bekliyor.
