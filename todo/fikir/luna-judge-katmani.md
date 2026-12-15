# Luna Judge Katmanı: Küçük Modelle Yapılandırılmış Karar Noktaları

- **Durum:** fikir — **ONAYSIZ BAŞLAMA** (kullanıcı fikri beğendi ve kaydetti; uygulamaya başlamadan açık onay gerekir)
- **Tarih:** 2026-12-15
- **Öncelik (kullanıcı):** 4. (Telegram durum sorusu) ve 5. (görev büyüklüğü → rol seçimi) özellikle istendi.
- **İlgili:** `todo/açık/arac-cagrisi-watchdog-ping.md` (ilk kullanım: watchdog luna kararı), `todo/açık/repo-omurga-redesign.md` (`Tool` / `schemars` sözleşmeleri), `todo/açık/ajan-mesaj-kuyrugu-ve-aninda-mesaj.md` (steer/queue/interrupt), `todo/açık/script-tabanli-arac-cagrisi-code-mode.md` (`search_all_features` fast ajanı)

## Fikir

Belirsiz, sabit kuralla çözülemeyen küçük kararlar için ucuz ve hızlı bir model (`fast` rolü; varsayılan `gpt-6-luna`, rol aday listesi + kota yönlendirmesiyle) **araçsız** ve **yalnızca şemalı çıktı** üreten bir "hakem" (judge) olarak kullanılır. Serbest metin yok: ya `bool` ya da küçük bir JSON nesnesi.

## Ortak Sözleşme (`Judge`)

```rust
// harness-agent (ACP/backends'e erişen katman); şema tipi harness-core'da olabilir
trait Judge {
    fn judge<T: DeserializeOwned + JsonSchema>(&self, task: &JudgeTask, data: &JudgeData)
        -> BoxCall<'_, JudgeOutcome<T>>;
}
enum JudgeOutcome<T> { Verdict(T), Fallback { reason: FallbackReason } }
```

- Çıktı `schemars` şemasıyla doğrulanır; şemaya uymayan / zaman aşımı / kota yok / backend hatası → **çağıranın tanımladığı güvenli varsayılan** (`Fallback`).
- Luna'nın hiçbir aracı yok (plan modu, `allow_agent_tools=false`, MCP yok); girdiler `<data>` bloğunda, `redact_secrets` sonrası, boyut sınırlı.
- Her karar + gerekçe audit'e ve (isteğe bağlı) Neovim/Telegram'a tek satır olarak düşer: `⏱ luna: wait (build %95 CPU)`.
- Sabit kurallar önce çalışır; luna yalnızca belirsiz kalan durumda çağrılır (maliyet ve gecikme düşük kalır).
- **Asla:** izin/onay vermek, hesap/token/kota kararı, süreç öldürmek, dosya/todo değiştirmek. Luna'nın etkisi yalnızca "daha dikkatli" tarafa veya bir öneri olabilir.

## Kullanım Yerleri

### 0. Watchdog ping kararı (ilk kullanım)
Ayrıntı: `todo/açık/arac-cagrisi-watchdog-ping.md` → "Luna kararı". Timer ping'i bastırırken 20. dakikada: `{verdict: "ping"|"wait", recheck_after_secs, reason}` veya `bool`. Hata → ping.

### 1. "Bitti" beyanı doğrulaması
Ajan turu "testler geçti / tamamlandı" diye kapatmadan önce son mesaj + son araç çıktılarının özeti (exit kodları, `FAILED`, `panicked`, `error[`) luna'ya verilir: `{consistent: bool, issue: string}`. Tutarsızsa ajana steer mesajı. Hata → kontrol atlanır (davranış bugünkü gibi).

### 2. Döngü tespiti
Aynı düzenleme / aynı başarısız komut / aynı araç argümanı N kez tekrarlanınca (sabit kural tetikler) luna'ya son K çağrı verilir: `{looping: bool, hint}`. True → ajana ping, alt ajansa parent'a bildirim. Hata → bildirim yok, sabit kural eşiği yükseldikçe yine de bildir.

### 3. Gelen mesajın aciliyeti
Ajan çalışırken Telegram/Neovim'den gelen düz mesaj için `{mode: "queue"|"steer"|"interrupt"}` önerisi ("dur, yanlış dosya!" → interrupt; "bitince şunu da yap" → queue). Açık komutlar (`/steer`, `/steer!`, `/interrupt`, `/queue`, `<C-CR>`) her zaman öncelikli. `interrupt` önerisi kullanıcıya tek tuşla onaylatılabilir (ilk aşamada otomatik interrupt yok). Hata → `queue`.

### 4. Telegram durum sorusu (**kullanıcı önceliği**)
"durum ne?", "takıldı mı?", "bitti mi?" gibi mesajlar için `{is_status_question: bool, scope: "all"|"current_job"|"named_job"}`. True → Main Agent tam bir LLM turu harcamadan, sunucu tarafında iş tablosu, subagent `status`, kuyruk (`queued=N`), watchdog durumu (son çıktı, süre, CPU) ve aktif timer'lardan özet üretilir; sır içermez, `redact_secrets`. İstenirse özet luna'ya kısa Türkçe metin olarak yazdırılabilir (yine araçsız). Hata/false → normal Main Agent turu.

### 5. Görev büyüklüğü → rol seçimi (**kullanıcı önceliği**)
`subagent(action="run")` çağrısında rol açıkça verilmemişse (veya `role="auto"`), görev metni + kapsam (dosya/crate sayısı ipuçları) luna'ya verilir: `{size: "small"|"medium"|"large", suggested_role, needs_middle_manager: bool}`. Kullanıcı kuralı otomatikleşir: büyük analiz/çok crate → coder middle manager + 4-5 fast alt ajan; küçük/mekanik → tek fast/coder. Rol açıkça verilmişse luna yalnızca uyarı ekler ("büyük iş tek fast ajana veriliyor"), kararı değiştirmez. Hata → çağıranın rolü / varsayılan.

### 6. Doküman bayatlığı
Commit/diff özeti → `{api_or_contract_changed: bool, docs: [path]}`; `docs check`'in `synced_at` kontrolüne ek "şu `API.md` güncellenmeli" uyarısı. Hata → uyarı yok.

### 7. Todo kapanış önerisi
Todo maddeleri + ilgili git log → `{done: bool, missing: [string]}`; yalnızca öneri, taşıma/kapama insan veya ana ajan işidir. Hata → öneri yok.

## Kullanılmayacak Yerler
- İzin/onay sınıflandırması (`permission_class::classify`) — luna en fazla "riskli görünüyor" uyarısı ekleyebilir, asla izin veremez.
- Hesap seçimi, token, kota, provision, pairing — deterministik kalır.

## Açık Sorular
- Backend başına structured output desteği (codex-acp, agy, claude-agent-acp): şema zorlaması mı, "yalnız JSON" prompt + doğrulama + 1 yeniden deneme mi?
- Gecikme bütçesi (ör. 3 sn) ve kota maliyeti; önbellek (aynı girdi → aynı karar).

## Danışma Sonuçları (Neon + Astra, 2026-12-15)

Ham raporlar: `docs/research/luna-judge-consult-2026-12-15.md` (her biri 4-5 fast ajanla ayrık tarama, salt okunur).

### Ortak bulgular (ikisi de aynı şeyi söylüyor)
- **Native structured output yok:** codex-acp / agy / claude-agent-acp / opencode backend'lerinde şema zorlaması yok → şema prompt'a gömülür, tüm yanıt katı JSON olarak parse edilir, `deny_unknown_fields` + sınırlı enum'lar, hata → anında fallback (en fazla 1 yeniden deneme, bütçe içinde).
- **Serbest metin alanı yok:** `reason` / `hint` / `summary` gibi alanlar yapılandırılmış sınırı deler (Astra) → enum kodlar + açıklamayı Rust tarafı yerel olarak üretir. Bool / küçük enum tercih.
- **#4 (Telegram durum):** v1'de luna cevap **yazmaz**; deterministik Türkçe şablon. Kanca: `crates/server/src/telegram/dispatch.rs` `ChatTarget::Main` dalı, `run_main_prompt`'tan önce (yetki ve kanal-token kontrollerinden sonra; onay yönlendirmesine dokunma). Ön filtre: medya yok, kısa (≤160 karakter), komut/yol/kod yok; açık durum ifadeleri deterministik yakalanır, luna yalnız belirsiz kalanlara. Şema: `{intent: "status"|"mixed"|"other", scope: "current"|"named"|"all"}`; iş kimliği deterministik çözülür. Veri: `MainAgentHub::status` (busy, pending_approvals, asks, queued) + handoff listesi + subagent/watchdog tabloları — **tüm nesneyi serileştirme**, sohbet/topic/proje görünürlüğünü ayrıca uygula. İlk aşama **gölge mod** (yanlış yakalama oranını ölç).
- **#5 (rol seçimi):** Kanca: `harness-agent/src/tools/subagent/exec.rs` (dry-run'dan sonra, worker/yerel dallanmadan önce) → `prepare.rs` `select_role`. `role="auto"` şu an doğrulamada reddediliyor (`settings.rs`) → açık opt-in sentinel olarak eklenmeli. Şema (Astra): `{size: "small"|"medium"|"large", kind: "scan"|"implementation"|"design", parallelizable: bool}`; öneri eşlemesi Rust'ta (büyük + paralel + çok crate → coder MM + ayrık fast işçiler). Açık rol/backend/model/izin/hesap **asla** ezilmez; yalnız not eklenir. Ek işçi otomatik açılmaz. Fallback: mevcut seçim.
- **Reddedilenler:** onay/RBAC/ACL/consent, hesap/kota/scope, sır tarama/redaksiyon, design-loop uzlaşma kapıları (luna sahte uzlaşma üretebilir), otomatik interrupt/preempt (yalnız öneri/düğme), handoff yeniden deneme kararı (yan etki tekrarı).
- **Yeri:** `workflow-core` Sans-IO kalır (gerekirse `Effect`), `worker-lite` ACP'siz kalır. Neon: saf tipler + `trait Judge` `harness-core`'da, `AcpJudge` `harness-agent`'ta. Astra: hepsi `harness-agent::judge`, kapalı task/verdict enum'u. **Karar bekliyor.**
- **Çağrı yolu:** `roles::resolve_role_with_eval` + kota yönlendirmesi, `oneshot` profiline benzer araçsız yürütme (plan modu, `allow_agent_tools=false`, MCP kapalı); normal subagent açma.
- **Önbellek/bütçe/audit:** bellek içi LRU (`task + şema sürümü + model + redakte girdi hash'i`), TTL 30 sn–5 dk; canlı watchdog kararları önbelleğe alınmaz. Bütçe: etkileşimli 1,5–3 sn, arka plan 3–8 sn. Audit yalnız meta veri: `{task, verdict, fallback_reason, latency_ms, model, cache_hit, input_hash}`.

### Riskler (yeni)
- **Luna soğuk başlangıç (Neon):** `gpt-6-luna` yalnız codex'te ve confined codex için havuz yeniden kullanımı kapalı (`acp/mod.rs` `pool_reuse_allowed`) → her karar için yeni `codex-acp` süreci 3 sn bütçeyi kaçırır. Ya araçsız sıcak bir judge havuzu, ya da zaten havuzlu `fast` adayları (haiku, agy flash).
- **`fast` ≠ luna (Astra):** Astra'nın 5 taramasının hepsi aday politikasıyla Haiku'ya gitti → backend başına gerçek gecikme, maliyet ve sınıflandırma doğruluğu ölçülmeden otomatik kısayol açılmamalı.
- **Araç izolasyonu doğrulanmalı (Astra):** claude-agent-acp strict modda `ToolSearch` meta verisi görünüyor → boş araç kümesi zorlanmalı; codex/agy/opencode için yerel araçların gerçekten kapalı olduğu doğrulanmadan backend kullanılmamalı. Normal plan-yazma yönergesi judge prompt'undan çıkarılmalı.
- **Özyineleme / fırtına (Neon):** judge çağrıları `is_judge_call` işareti taşır (watchdog/döngü/done/rol kararlarına girmez, derinlik sayacını artırmaz) + dakikalık devre kesici (açıkken anında fallback).
- **Watchdog teslimi (Astra):** steer araç sonucuyla teslim ediliyor (`acp/callbacks.rs`) → kalıcı olarak takılı bir araç için ayrı bir bildirim yolu gerekir.
- **#1 "bitti" kontrolü (Neon):** her tur sonunda çalıştırma; yalnız deterministik hata işaretleri (exit≠0, `FAILED`, `error[`) varsa, tur başına en fazla 1 steer.
- **`<data>` kaçışı (Neon):** her yerde ASCII büyük/küçük harf duyarsız `escape_data_close`; `harness-core/src/inbox.rs` şu an yalnız küçük harf `</data>` kaçırıyor → ayrıca düzeltilmeli (küçük güvenlik bulgusu).
- **Neovim (Neon):** `nvim_bridge/tab_methods.rs` `repl/steer`'i `Submit`'e eşliyor olabilir (`SubmitNow` değil) → doğrula.

### Yeni kullanım yeri adayları (öneri sırası, hepsi yalnız öneri/annotasyon)
1. **Handoff özeti (Neon, yüksek tasarruf):** temiz biten handoff için tam Main Agent turu yerine `{needs_main_turn: bool}`; false → tek satırlık deterministik özet. Fallback: tam tur.
2. **Bozuk manager raporu (Astra):** `main_agent/workflow.rs` biçimsiz MM raporlarını hep başarısız sayıyor → `{needs_human: bool}`; başarısızlık korunur, yalnız "insana bak" teşhisi eklenir.
3. **Bug tekrarı (Neon):** `server/bugs/store.rs` parmak izi kaçırınca aynı bileşendeki açık hatalar → `{duplicate_of, high_confidence}`; yalnız "olası tekrar" notu, rapor asla düşürülmez.
4. **Design-loop tekrarlayan itiraz (Astra + Neon):** yeniden ifade edilmiş itirazlar çıkmazı kaçırıyor → `{repeat_of: index|null}`; yalnız UI'da "olası tekrar", uzlaşma kuralları değişmez.
5. **Kapsam isteği tutarsızlığı (Astra):** `client/escalation.rs` scope isteğinde gerekçe ile gerçek hedef/erişim çelişiyor mu → `{mismatch: bool}`; yalnız sabit uyarı, asla onay önermez, render'ı geciktirmez.
6. **Skill sıralaması (Neon) / bilgi bankası eşit skorlar (Astra):** Türkçe/çekimli tetikleyicileri kaçıran ASCII eşleşme veya BM25 beraberliği → en fazla 3 id önerisi; yalnız sıralama/işaret. (Astra: skill için tekrar eden gecikme değmez — düşük öncelik.)
7. **Bilinmeyen hata sınıfı (Neon):** `harness-core/src/error.rs` `classify_error_text` → `Unknown` iken `{transient: bool}` yalnız yeniden deneme ipucu; auth/kota asla.
8. **Shell risk rozeti (Neon):** yalnız politika zaten `Ask` iken `{risk: low|med|high}` rozeti; politikayı asla gevşetmez.
9. **Kuyruktaki eski prompt (Neon):** tur bitince kuyruktaki mesaj zaten cevaplanmış mı → yalnız UI rozeti, otomatik silme yok.

### Kullanıcı kararları (2026-12-15)
- **Judge modeli:** haiku ve luna arasında **rastgele seçim** (ikisi de `fast`); ölçüm aşamasında hangi modelin karar verdiği audit'e yazılır (gecikme/doğruluk karşılaştırması).
- **Codex havuzu:** codex ACP süreçleri bug 007 gereği havuzlanmıyor (`acp/mod.rs` `pool_reuse_allowed`: bwrap maskeleri ve workspace bind'i — salt okunur / `AutoAll` yazılabilir — başlatmada sabitleniyor, paylaşım yanlış sınırı sunabilir). Judge için güvenli çözüm: **anahtarlı havuz** — yeniden kullanım yalnız `(backend, hesap, workspace kökü, yazma modu, maske kümesi hash'i)` birebir aynıysa. Judge için sabit profil: araçsız, plan modu, boş geçici cwd, salt okunur bind → hesap başına sıcak tek bir judge süreci güvenle tutulabilir. Aynı anahtar fikri normal codex oturumlarına da genellenebilir (ayrı iş; bug 007 artık risk notu ile birlikte değerlendirilmeli).
