# Araç Çağrısı Watchdog'u: 20 Dakika Sessiz Kalan Çağrıda Ajana Otomatik Ping

- **Durum:** açık
- **Tarih:** 2026-12-15
- **İlgili:** `todo/açık/ajan-mesaj-kuyrugu-ve-aninda-mesaj.md` (steer/inbox teslimi), `todo/açık/script-tabanli-arac-cagrisi-code-mode.md` (`bash_bg` + `wait`, subagent handle'ları), `todo/açık/repo-omurga-redesign.md` (`Tool` sözleşmesi)

## Bağlam

2026-12-14/15 gecesi `cargo test --workspace` içindeki bir `harness-agent` testi (`child_session_autoread_consumes_single_use_preapproval_once`) onay sorusu beklerken sonsuza kadar asılı kaldı; süreç **11,5 saat %0 CPU** ile bekledi ve kimse fark etmedi. Aynı sorun ajanlarda da var: bir araç çağrısı (shell, `subagent wait`, fleet işi, uzun build) takılırsa ajan da onunla birlikte sessizce bekliyor. Kullanıcı isteği: böyle takılmalar otomatik fark edilsin.

## İstenen Davranış (kullanıcı, 2026-12-15)

1. Bir ajan bir araç çağrısı yaptı ve çağrı **20 dakikadır** bitmedi / çıktı üretmedi ise harness ajana **otomatik bir ping** gönderir; ajan durumu kontrol eder (çıktıya bakar, süreç canlı mı, CPU kullanıyor mu, gerekirse iptal eder ya da beklemeye devam eder).
2. Ajan o çağrı için **kendisi bir timer / beklenen süre** belirlediyse ping atılmaz (ajan zaten kontrol edeceğini söylemiştir).
3. "Ya da buna benzer bir yapı" — aşağıdaki tasarım taslağı bu esnekliği kullanır.

## Tasarım Taslağı

- **İzleme:** her uzun süren araç çağrısı için `{call_id, tool, started_at, last_output_at, expected_secs?, timer_until?}` tutulur (ACP `tool_call` / `tool_call_update` olaylarından, harness'ın kendi araçlarında doğrudan).
- **Eşik:** varsayılan 20 dk (`settings.json` → `watchdog.idle_secs`, rol/backend bazında ezilebilir). Sayaç *son çıktıdan* itibaren işler (çıktı akmaya devam eden uzun build ping almaz) — ayrıca toplam süre için ikinci bir üst eşik (ör. 2 saat) seçeneği.
- **Timer / beklenen süre bildirimi (ping'i bastırır):**
  - araç argümanında `expected_secs` / `timeout_ms` verilmişse o süre dolana kadar ping yok;
  - ajan `watch(call_id, until)` ya da `inbox`/kuyruk üzerinden "şu saatte bakacağım" timer'ı kurduysa (code-mode'da `wait(handle, timeout=...)`, arka plan işinde zamanlayıcı) ping yok;
  - timer dolduğunda ajan kendisi bakmadıysa normal ping akışı devreye girer.
- **Ping teslimi:** mesaj kuyruğunun **steer** yolu ile (çalışan tura, bir sonraki araç sonucuna ek) — ajan araç sonucunu beklerken tur ilerlemiyorsa harness, çağrıyı bozmadan, ACP `session/prompt` devamı / inbox `interrupt` olmayan bir "durum notu" ile turu uyandırır. Metin örneği: `[watchdog] shell "cargo test --workspace" 20 dk'dır çıktı üretmedi (CPU %0, pid 183138). Durumu kontrol et: bekle / çıktıyı incele / iptal et.`
- **Zenginleştirme:** ping'e süreç sağlığı eklenir — CPU kullanımı, son çıktı satırı, alt süreçler (ör. asılı test ikilisi), `has been running for over 60 seconds` gibi libtest uyarıları.
- **Tekrar:** ajan cevap vermezse veya "beklemeye devam" derse bir sonraki ping eşik × 2 sonra (üstel), en fazla N kez; sonra Main Agent / Telegram'a "ajan X takılı olabilir" bildirimi (sır içermeden, `redact_secrets`).
- **Kapsam:** Main Agent, Middle Manager, subagent'lar (parent'a da bildirim), fleet worker işleri; Neovim/Telegram'da görünür ("⏱ watchdog: … 20 dk").
- **Güvenlik:** ping yalnızca durum bilgisi taşır; araç çıktısından alıntı `<data>` içinde ve redakte edilmiş; watchdog hiçbir zaman kendiliğinden süreç öldürmez (kullanıcı kuralı: "20 dakika sınır koyma, timer kur ve kontrol et"), kararı ajan/insan verir.

## Yapılacaklar / Doğrulama

- [ ] Tasarım danışmanlığı (codex designer + agy Gemini): ACP'de araç beklerken turu uyandırmanın backend başına yolu (claude-agent-acp, agy, codex-acp, opencode), steer ile ilişkisi.
- [ ] Çağrı izleme kaydı + eşik + timer/expected bildirimi (`harness-agent` ACP katmanı; harness araçları için `Tool` sözleşmesine `expected_secs` meta alanı — redesign ile uyumlu).
- [ ] Ping teslimi (inbox steer) + süreç sağlığı özeti (CPU, son çıktı, alt süreçler).
- [ ] Tekrar politikası + Main Agent/Telegram/Neovim bildirimi.
- [ ] Testler: 20 dk (test saatinde kısaltılmış) sessiz çağrı → ping; timer kurulu çağrı → ping yok, timer dolunca ping; çıktı akan çağrı → ping yok; watchdog süreç öldürmez; redaksiyon.
- [ ] Dokümanlar: `mini_harness -h agent`, AGENTS.md, ilgili crate dokümanları.
