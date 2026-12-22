# TODO

> Son güncelleme: 2026-12-14 (`main`). Tüm işler tekil dosyalar hâlinde [`todo/`](todo/info.md) dizinine taşınmıştır. Kurallar, adlandırma ve dosya şablonu için **[`todo/info.md`](todo/info.md)** dosyasını oku.
>
> **Tamamlanan ana fazlar (arşivden düşüldü):** Orchestrator Faz 1–7 (`ScopeSet`, Subagent Escalation, Worker→Server→Human Escalation, `MainAgent`, `ProvisionBroker`, Projects/Middle Manager, İzole Skill Sistemi Faz 5b, Workflow Core + Design Loop Faz 6/6b), Telegram Bot API Faz 1–7 (`ToolGroup::Telegram`, medya deposu, `agy` izole geçici dizin ses transkripti, `/mode` + `MainApprovalMode`, event-driven handoff completion trigger, `schedule`), Neovim Admin TUI, Web UI’nin kaldırılması (2026-12-14, kaynak `web` dalında), bearer kimlik doğrulamalı Admin HTTP/SSE API, 1. Dalga Godfile bölmesi (`server.rs`, `nvim_bridge.rs`, `worker.rs`, `api.rs`, `repl.rs`), `architecture.md` güncellemesi ve `mini_harness -h agent`.

---

## Dizin İndeksi

### [`todo/açık/`](todo/açık/) — Aktif İşler & Canlı Doğrulama
- [Repo Omurga Redesign: Merkezi Kayıtlar, Ortak Trait'ler, Kendiliğinden Yayılan Özellikler (SIRADAKİ İŞ)](todo/açık/repo-omurga-redesign.md)
- [Araç Çağrısı Watchdog'u: 20 dk Sessiz Çağrıda Ajana Otomatik Ping](todo/açık/arac-cagrisi-watchdog-ping.md)
- [Gerçek Backend Canlı Doğrulama](todo/açık/gercek-backend-canli-dogrulama.md)
- [Ajan Mesaj Kuyruğu Revizyonu: Kuyruk + Anında Mesaj + Otomatik Okuma + Bitirmeden Önce Kontrol](todo/açık/ajan-mesaj-kuyrugu-ve-aninda-mesaj.md)
- [Kişisel Manager: `fast` / `coder` Subagent'ları ve Kullanıcıya Özel Ajan Sınırı](todo/açık/kisisel-manager-subagent-ve-kullanici-limiti.md)
- [Script Tabanlı Araç Çağrısı ("Code Mode") — `run_script`](todo/açık/script-tabanli-arac-cagrisi-code-mode.md)
- [Canlı Ajan Takipçisi (Agent Tracker) — `bug_f50d41b3dc4d`](todo/açık/ajan-takipci-agent-tracker.md)

### [`todo/biten/`](todo/biten/) — Tamamlanan İşler
- [Yeni Dokümantasyon Şeması: `ARCHITECTURE.md` + `API.md` + Alt Modül `ARCH.md`](todo/biten/yeni-dokumantasyon-semasi.md)
- [Codex / ChatGPT Backend'i + `chatgpt` Hesap Ailesi](todo/biten/codex-acp-backend.md)
- [Rol Aday Listeleri (`role_candidates`): `backend/model-seviye` Sıralı Seçim ve Kota Geçişi](todo/biten/coder-agy-sonnet-ve-backend-failover-sirasi.md)
- [Rol Aday Listesini Main Agent JSON Dosyasına Taşı](todo/biten/rol-adaylari-main-agent-json.md)
- [Hesap İzolasyonu: `bwrap` Varsayılan Olarak Yalnız Dotfile (tmpfs Yok)](todo/biten/hesap-bwrap-yalniz-dotfile.md)
- [Main Agent `full-auto` (Tam Otomatik) Modu](todo/biten/main-agent-full-auto-modu.md)
- [Remote `connect`: `--role` / `--account` ve Sunucu Hesap Yönlendirmesi](todo/biten/remote-connect-role-ve-hesap-yonlendirme.md)
- [Telegram Mesaj Formatlama Cilalaması (Markdown → HTML)](todo/biten/telegram-markdown-formatlama-cilalama.md)
- [`agy` Oturum İzolasyonu, Yaşam Döngüsü ve Otomatik Temizlik (GC)](todo/biten/agy-session-retention.md)
- [Otomatik Bug Report → Bug-Fix → Self-Update Döngüsü (`bug_report` + `/bugs`)](todo/biten/otomatik-bug-report-fix-update-dongusu.md)
- [MainAgent Bilgi Bankası & İndeksli Proje Wiki / Arama Motoru](todo/biten/mainagent-bilgi-bankasi-ve-proje-wiki.md)
- [Neovim Chat: Markdown Görsel Temizliği (`**`, `---`, `#`, `` ` ``) ve Çift Fence Giderme](todo/biten/neovim-chat-markdown-render-ve-fence-temizligi.md)
- [Neovim UI: Toolcall İç İçe (Nested) Fold & Araç Adı Etiketleri](todo/biten/neovim-toolcall-ic-ice-fold-ve-arac-etiketleri.md)
- [UI Ajanı Ara İlerleme Geri Dönüşü ve Canlı Durum Akışı](todo/biten/ui-ajan-ara-ilerleme-geri-donusu.md)
- [Kuyrukta (Queue) "Şimdi Gönder" Seçeneği ve Kuyruk Yönetimi](todo/biten/kuyrukta-simdi-gonder-ve-kuyruk-yonetimi.md)
- [SQL Veri Deposu ve Şema Migrasyon Sistemi (SQLite)](todo/biten/sql-veri-deposu-ve-migrasyon.md)
- [Neovim Chat İçi Tıklanabilir Dosya Linkleri & Salt-Okunur Sekme Görüntüleme](todo/biten/neovim-dosya-linkleri-ve-readonly-goruntuleme.md)
- [`cache_robin` Hesap Seçim Stratejisi & `agy` In-Band Kota Failover](todo/biten/cache-robin-ve-agy-quota-failover.md)
- [Web Araştırma & Tarayıcı Subagent'ı](todo/biten/web-arastirma-tarayici-subagent.md)
- [Telegram Middle Manager Kanalı, Proje Yöneticisi Mesaj Yetkisi & `/projects` Yönetimi](todo/biten/telegram-middle-manager-kanali-ve-projects.md)
- [Hesap Önceliği (`priority`) ve Canlı Kota Bazlı Seçim (`highest_quota`)](todo/biten/hesap-onceligi-ve-canli-kota-secimi.md)
- [UI Güncellemesi (Web & Neovim)](todo/biten/ui-guncellemesi-web-ve-neovim.md) *(Web UI sonradan kaldırıldı; tarihsel kayıt)*
- [OIDC / SSO Canlı Doğrulama (iptal: özellik kaldırıldı)](todo/biten/oidc-sso-canli-dogrulama.md)
- [Auto-Compact İyileştirmesi](todo/biten/auto-compact-iyilestirmesi.md)
- [Çoklu Hesap Profilleri & Kota Failover](todo/biten/coklu-hesap-profilleri-ve-kota-failover.md)
- [Dinamik Rol & Backend Oto-Seçici](todo/biten/dinamik-rol-ve-backend-oto-secici.md)
- [Faz 4d — Eşleştirme Kodu (`worker --pair`)](todo/biten/device-pairing-worker-pair.md)
- [Opus Güvenlik Sertleştirme Notları](todo/biten/opus-guvenlik-sertlestirme-notlari.md)
- [2. Dalga Godfile Bölmesi](todo/biten/ikinci-dalga-godfile-bolmesi.md)

### [`todo/fikir/`](todo/fikir/) — Gelecek Fikirler (`ONAYSIZ BAŞLAMA`)
> **⚠️ ÖNEMLİ:** Bu klasördeki maddelere kullanıcı açıkça onay vermeden **kesinlikle başlanmaz**.
- [Luna Judge Katmanı: Küçük Modelle Yapılandırılmış Karar Noktaları](todo/fikir/luna-judge-katmani.md) — **ONAYSIZ BAŞLAMA**
- [Clap Builder ile Dinamik Araç Alt Komutları (Astra'nın S2 önerisi)](todo/fikir/clap-dinamik-arac-alt-komutlari.md)
- [Büke + `efevm` Dinamik Komut / Mod Sistemi](todo/fikir/buke-efevm-dinamik-komut-mod-sistemi.md)
- [İsteğe Bağlı Küçük Takip İşleri](todo/fikir/istege-bagli-kucuk-takip-isleri.md)
- [Roblox Oyun Geliştirme Deneme Ortamı (Stud + Monitörsüz GPU Masaüstü + Video)](todo/fikir/roblox-stud-oyun-test-ortami.md)
- [Modül Kartı + Sub-Manager Hafızası](todo/fikir/modul-karti-ve-sub-manager-hafizasi.md)
- [Vektörel Bilgi Bankası: Bilge-embedding-1B + Karma Arama](todo/fikir/vektorel-bilgi-bankasi-bilge-embedding.md)
- [Worker Ayar Profili: Kısıtlamasız VM Worker (root + saf bash + dnf)](todo/fikir/worker-ayar-profili-kisitlamasiz-vm-worker.md)
- [Canlı Ses / Mikrofon Desteği (agy + MCP köprüsü, Discord ses odası)](todo/fikir/canli-ses.md) — **ONAYSIZ BAŞLAMA**
- [Uzak Masaüstü & PTY: RDP/VNC + RustDesk Desteği](todo/fikir/uzak-masaustu-rdp-pty-rustdesk.md) — **ONAYSIZ BAŞLAMA**
- [API Backend: Modele Doğrudan HTTP API ile Bağlanma](todo/fikir/api-backend-dogrudan-model-ucu.md) — **ONAYSIZ BAŞLAMA**
- [Ortak Mesajlaşma Altyapısı: Telegram, Discord, WebUI Tek Katmanda](todo/fikir/ortak-mesajlasma-altyapisi.md) — **ONAYSIZ BAŞLAMA**
