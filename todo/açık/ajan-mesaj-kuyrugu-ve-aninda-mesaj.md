# Ajan Mesaj Kuyruğu Revizyonu: Kuyruk + Anında Mesaj + Otomatik Okuma + Bitirmeden Önce Kontrol

- **Durum:** açık
- **Tarih:** 2026-12-13

## Bağlam (bugünkü durum)

Çalışan bir ajana tur sürerken mesaj iletmenin ortak bir mimarisi yok; her yüzey kendince davranıyor:

- **Main Agent** (`crates/server/src/main_agent/mod.rs` `start_turn`): ajan meşgulse yeni prompt `PromptError::Busy` ile **reddedilir** (Telegram/Web kullanıcısı tekrar göndermek zorunda). `schedule.rs` de meşgulse atlar.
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
  - Web Admin / SSE: kuyruk görünümü.
- **Güvenlik:** kuyruk mesajları kullanıcı girdisi kadar güvenilir — kaynağı (`from`) korunur; subagent/worker çıktısından gelen mesajlar `<data>` içinde verilir; yetkisiz kaynak kuyruğa yazamaz; `redact_secrets` kuyruk loglarında uygulanır; Telegram `Notify` sohbetleri kuyruğa yazamaz. `MainAgentHub::turn` non-reentrant kuralı: kuyruk boşaltma `start_turn` dışından, kilit bırakıldıktan sonra tetiklenir (deadlock yok).

## Yapılacaklar / Doğrulama

- [ ] Tasarım danışmanlığı (Astra, advisor): backend başına tur-içi enjeksiyon yetenekleri, steer'in araç-sonucu iliştirme vs cancel+resume seçimi, kalıcılık, birleştirme politikası.
- [ ] `AgentInbox` çekirdeği + birim testleri (sınırlar, sıra, birleştirme, kalıcılık).
- [ ] `inbox` MCP aracı + "bitirmeden önce kontrol" talimatı + tur sonu otomatik devam kancası.
- [ ] `subagent(action="message")` + broker yolu (uzak/derin subagent'lar dahil).
- [ ] Main Agent: `Busy` reddi yerine kuyruk; Telegram `/steer`, `/queue`; schedule meşgulken kuyruğa.
- [ ] Neovim kuyruk + steer tuşu + headless Lua testleri; Web/SSE görünümü.
- [ ] Testler: meşgulken 3 mesaj → sırayla işlenir; steer çalışan turda görülür; ajan bitirmeden `inbox` okur; tur sonu kancası okunmamış mesajı kaçırmaz; deadlock yok; yetkisiz kaynak reddi.
- [ ] Dokümanlar: `architecture.md`, ilgili crate mimarileri, `mini_harness -h agent`, AGENTS.md'deki `message` aksiyonu açıklaması.
