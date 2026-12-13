# Script Tabanlı Araç Çağrısı ("Code Mode") — `run_script` MCP Aracı — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-13
- **İlgili:** `todo/fikir/roblox-stud-oyun-test-ortami.md` (Senaryo Betiği / `mh_desktop` — aynı mekanizma), `todo/fikir/vektorel-bilgi-bankasi-bilge-embedding.md` (`mh.kb`)

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden tasarım kesinleştirme, kodlama veya bağımlılık (Python yorumlayıcı, Monty vb.) ekleme yapılmaz.

## Fikir

Ajan tek tek araç çağırmak yerine araçları fonksiyon olarak kullanan kısa bir Python betiği yazar; harness betiği çalıştırır, ajan yalnızca `print` edilen çıktıyı okur. Kullanıcının örneği:

```python
read("filename"); print("---file out---")
bash("some bash command")
sleep(2)
timer = bash_bg("some long running script")
wait(timer)
```

Benzer yaklaşımlar: Anthropic "code execution with MCP" / programmatic tool calling, Cloudflare Code Mode, smolagents CodeAgent, CodeAct makalesi.

## Kazanç

- **Daha az tur:** `ls` → N×`read` → `grep` zinciri tek çağrı.
- **Daha az token:** ara çıktılar bağlama girmez; betik filtreler, yalnızca `print` edilen döner.
- **Kontrol akışı:** döngü, koşul, paralel/arka plan işi (`bash_bg` + `wait`), zamanlama.
- **Tek yönetim noktası:** betikteki her fonksiyon harness'a RPC → guard, scope, redaction, audit tek yerden.

## Taslak Tasarım

- **Konum:** mevcut araçların **yerine değil yanına** tek MCP aracı: `run_script(code, timeout_secs, max_output)`. Backend'lerin (claude/agy/opencode) yerleşik araçlarını değiştiremeyiz; basit işte tek çağrı, zincirde betik.
- **Güvenlik sınırı harness'ta:**
  - Betik `bwrap` içinde, `net=off`, doğrudan dosya erişimi yok/kısıtlı (yalnız salt-okunur çalışma alanı + geçici dizin).
  - `read/ls/search/bash/...` fonksiyonları Unix soketi üzerinden harness'a JSON-RPC yapan ince stub'lar → `WorkspaceGuard`, `ScopeSet`, `<data>/accounts` hard-deny, `redact_secrets` aynen geçerli.
  - Python'un kendi `open()`/`subprocess`/`socket`'i korumaları atlatma yolu olmamalı (sandbox ile kısıtlanır ya da kısıtlı yorumlayıcı kullanılır).
- **Ortak kütüphane `mh`:** `mh.fs` (ls/read/search/edit/write), `mh.shell` (bash/bash_bg/wait/kill), `mh.desktop` (Roblox fikrindeki `run_script`), `mh.kb` (bilgi bankası), `mh.subagent`. Hepsi aynı RPC kanalı.
- **Onay modları:**
  - `auto-read`: yalnız salt-okunur fonksiyonlar; yazma/bash çağrısı hata döner.
  - `ask`: yazma/bash çağrısında betik **duraklar** ve onay bekler (güvenli, yavaş) **veya** betiğe baştan "şu araçlar + şu kapsam" izni (tek onay).
  - `auto-all` / `full-auto`: mevcut kurallar.
- **Hata ve çıktı:** istisna izi (traceback) ajana döner; zaman aşımı; çıktı sınırı + kırpma notu; kısmi başarı raporu (hangi çağrı nerede düştü).
- **Audit:** her iç çağrı `script_id` + sıra no ile ayrı olay; betik metni (redaksiyon sonrası) kaydedilir.

## Dil / Yorumlayıcı Seçenekleri

| Seçenek | Artı | Eksi |
|---|---|---|
| Host `python3 -I` + bwrap | Tam Python uyumu, modeller iyi biliyor | Sandbox'a bağımlı; Python kaçış yüzeyi geniş |
| Rust gömülü kısıtlı Python (ör. pydantic **Monty**) | Harness içinde, dosya/ağ sıfırdan kapalı, hızlı başlangıç | Alt küme; olgunluğu doğrulanmadı |
| Starlark (`starlark-rust`) | Deterministik, güvenli, olgun | Python değil; `while`/istisna yok, modeller daha az tanıdık |

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] Yorumlayıcı seçimi (Monty olgunluk incelemesi dahil).
- [ ] Aşama 1: salt-okunur alt küme (`ls`, `read`, `search`, auto-read `bash`) + RPC stub'ları + bwrap.
- [ ] Ölçüm: fast ajanlarla aynı görevler, klasik araç çağrısı vs betik — token, tur sayısı, süre, hata oranı.
- [ ] Aşama 2: yazma araçları, `bash_bg`/`wait`, `ask` modu onay entegrasyonu.
- [ ] Aşama 3: `mh.desktop` (Roblox/oyun testi) ve `mh.kb` ile birleşme.
