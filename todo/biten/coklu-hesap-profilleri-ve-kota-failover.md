> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Çoklu Hesap Profilleri (`claude@acc` / `agy@acc`), Yönetim, Usage & Kota Failover

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Öncesinde `claude` ve `agy` tek varsayılan hesapla çalışıyordu (`crates/harness-agent/src/settings.rs` içindeki `custom_backends` yalnızca `cmd`/`args` tutuyordu). LXC yerine hafif process-bazlı izolasyon hedeflendi.

## Yapılacaklar / Doğrulama

- [x] **İsimlendirme, Etiketler & İzolasyon:** Her hesabın benzersiz bir `name`'i (örn. `claude-work`, `agy-backup`) ve opsiyonel `tags`'leri (`paid`, `fast-only`, `backup`) olur. Kimlik verileri `<data>/accounts/<name>/` (`0700`) altında tutulur; `claude` için `CLAUDE_CONFIG_DIR` veya `bwrap --bind <hesap_dizini> ~/.claude`, `agy` için Linux `bwrap --bind <hesap_dizini> ~/.gemini` ile yalnızca kimlik dizini soyutlanır (gerçek `$HOME` ve `cwd` bozulmaz, sıfır container/ek RAM yükü).
- [x] **Hesap Ekleme & Yönetim (CLI, Telegram, Web — yalnızca insan):**
  - CLI: `mini_harness account add <name> --backend claude|agy [--tag ...]`, `list`, `check`, `usage`, `enable|disable`, `tag`, `remove` (`bwrap` içinde doğrudan `claude auth login` / `agy` OAuth akışını başlatır).
  - Telegram Admin (`/accounts`): `/accounts` (liste + durum), `/accounts add <name> <claude|agy> [tags...]` (arka planda `bwrap` login başlatır, yakalanan OAuth linkini Telegram'a atar ve gerekirse kodu reply ile stdin'e iletir), `/accounts enable|disable|tag|check|usage|remove`.
  - Güvenlik: Hesap oluşturma/login/silme/enable-disable yalnızca insan (Telegram Admin, Web Admin + step-up veya CLI) tarafından yapılabilir; LLM / `MainAgent` asla hesap değiştiremez veya credential dizinine erişemez (yalnızca salt-okunur `name`/`backend`/`tags`/`healthy|cooldown` özeti görür).
- [x] **Hesap Bazlı Usage & Kota Takibi:**
  - `agy`: İlgili hesabın `bwrap` izolasyonunda doğrudan `agy usage` çalıştırılıp gerçek kota/reset bilgisi okunur.
  - `claude`: Yerleşik CLI usage komutu olmadığından her ACP turunun `TokenUsage` + `cost_usd` verisi `account_name` bazında 5-saatlik kayan pencere + günlük/haftalık sayaç olarak kaydedilir (`GET /api/usage` + `/accounts usage`); ayrıca `429`/kota hatalarından dönen reset zamanı parse edilip `cooldown_until` olarak işlenir.
- [x] **Havuz, Paralel Kullanım & Failover:** ACP `PoolKey`'e `account: Option<String>` eklenir (hesaplar ayrı ACP süreçlerinde kendi `session_cap = 5` kotası ve preset yetenekleriyle çalışır). Strateji config'den seçilebilir (`strategy = "failover" | "least_loaded" | "round_robin"`): aynı `session_id` her zaman aynı hesaba yapışır (**sticky session** — prompt cache bozulmaz), farklı oturumlar/projeler/paralel subagent'lar hesaplar arasında paralel dağıtılır; `FailureKind::Quota` veya `429` alan hesap geçici cooldown'a alınıp trafik otomatik sağlıklı hesaplara kaydırılır.
- **Doğrulama:** `cargo fmt/check`, birim/entegrasyon testleri ve Opus güvenlik denetimi ile doğrulandı.
