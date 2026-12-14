# Script Tabanlı Araç Çağrısı ("Code Mode") — `run_script` MCP Aracı — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA` · sıra: `repo-omurga-redesign.md` bittikten sonra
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

## Tasarım Notları (kullanıcı, 2026-12-14) — hâlâ `ONAYSIZ BAŞLAMA`

### 1. Kalıcı yorumlayıcı oturumu (REPL)

- Ajan oturumu başına uzun yaşayan bir yorumlayıcı (Jupyter kernel gibi): `x = read("a.rs")` sonraki `run_script` çağrısında da yaşar.
- Boşta kalma süresi / oturum kapanınca süreç öldürülür; bellek + süreç sınırı; `reset()` ile temizlenir.
- `session/load` / resume sonrası değişkenler kaybolur; ajana açıkça bildirilir (`[repl state reset]`).
- Yorumlayıcı seçimine etkisi: host `python3 -I` + `bwrap` kalıcı süreçle kolay; Monty için durum anlık görüntüsü (snapshot) desteği doğrulanmalı; Starlark her çalıştırmada sıfırdan başladığı için zayıf aday.

### 2. Subagent'lar future/handle olarak

```python
a1 = coder("X'i düzelt", backend="codex", files=["src/a.rs"])
a2 = fast("Y nerede kullanılıyor?")
r1, r2 = wait([a1, a2])              # timeout=, any=True seçenekli
a3 = a1.then(lambda r: coder(f"testleri yaz: {r.summary}"))
a1.message("şunu da ekle", mode="steer")   # mesaj kuyruğu: queue | steer | interrupt
print(r2.text[:2000])
```

- `coder()` / `fast()` / `designer()` / `advisor()` / `research()` hemen handle döndürür; arkada mevcut `subagent` iş sistemi (rol adayları, kota dağılımı, derinlik ve paralellik sınırları, onay modları) aynen çalışır.
- Handle metotları: `.wait()`, `.status()`, `.then(fn)`, `.cancel()`, `.message(text, mode=...)`; sonuç nesnesi `text`, `summary`, `files_changed`, `usage` alanlarını taşır.
- Coder işleri 20+ dakika sürebilir; betik zaman aşımı kısa olduğundan **handle'lar kalıcı oturumda yaşamalı**: ajan betiği bitirip başka iş yapar, sonraki çağrıda `wait(a1)` der (madde 1'e bağımlı).
- Uzun subagent çıktıları ajan bağlamına girmez; betik yalnız gerekeni `print` eder.

### 3. Keşif: prompt'a gömmek yerine `help`

Bütün API'yi sistem prompt'una gömmek yerine ajan ihtiyaç duydukça keşfeder; işine yaramayan araç/MCP tanımları bağlamı şişirmez. Prompt'ta yalnız tek satırlık giriş: "`help()` ile başla".

- `help()` / `help(mh)` → modül listesi ve tek satırlık açıklamalar.
- `help(mh.subagent)`, `help(mh.read)` → imza, parametreler, örnek, onay modu gereksinimi.
- `list_all_features()` → `mh` altındaki bütün yeteneklerin (harness araçları, bağlı MCP sunucularının araçları, skill'ler) kısa, makine-okur kataloğu.
- `search_all_features("gdrive'a nasıl dosya yüklerim")` → bir **fast** ajan `list_all_features()` kataloğunu okuyup soruya uyan birkaç özelliği (imza + kısa örnek) döndürür; ana ajanın belleği şişmez.
- Harici MCP sunucularının araçları da `mh.mcp.<sunucu>.<araç>` altında aynı katalogdan keşfedilir; kullanılmayan MCP şemaları ana ajanın araç listesine hiç girmez.
- Katalog harness tarafında üretilir (güvenilir kaynak); MCP araç açıklamaları güvenilmeyen veri olarak `<data>` içinde verilir.
- **Sınıf yapısı (kullanıcı kararı):** her modül (`mh.fs`, `mh.shell`, `mh.subagent`, `mh.kb`, `mh.desktop`, `mh.mcp.<sunucu>` …) ortak bir `Help` taban sınıfından türeyen bir sınıftır. Taban sınıf tek tip bir arayüz sağlar:
  - `help()` → modül açıklaması + üyelerinin tek satırlık listesi; `help("read")` / `help(mh.fs.read)` → üye ayrıntısı (imza, parametreler, dönüş, örnek, gereken onay modu).
  - `features()` → `list_all_features()` kataloğuna giren makine-okur kayıtlar (`name`, `signature`, `summary`, `permission`, `tags`).
  - Alt modüller iç içe sınıf olabilir (`mh.mcp.gdrive`); global `help(x)` her nesnede `x.help()`'e yönlenir, `list_all_features()` ağacı bu arayüzle dolaşır.
  - Açıklamalar tek kaynaktan gelir (sınıf/metot docstring'i veya harness araç şeması); `help` çıktısı ile gerçek imza ayrışamaz (testle doğrulanır).

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] Yorumlayıcı seçimi (Monty olgunluk incelemesi dahil).
- [ ] Aşama 1: salt-okunur alt küme (`ls`, `read`, `search`, auto-read `bash`) + RPC stub'ları + bwrap.
- [ ] Ölçüm: fast ajanlarla aynı görevler, klasik araç çağrısı vs betik — token, tur sayısı, süre, hata oranı.
- [ ] Aşama 2: yazma araçları, `bash_bg`/`wait`, `ask` modu onay entegrasyonu.
- [ ] Kalıcı yorumlayıcı oturumu + subagent handle'ları (`wait`/`then`/`cancel`/`message`).
- [ ] `help` / `list_all_features` / `search_all_features` (fast ajan ile) keşif katmanı; MCP araçlarının `mh.mcp.*` altında tembel yüklenmesi.
- [ ] Aşama 3: `mh.desktop` (Roblox/oyun testi) ve `mh.kb` ile birleşme.
