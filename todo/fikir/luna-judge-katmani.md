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
- Neon / Astra danışması + fast ajan taraması ile ek kullanım yerleri (2026-12-15 başlatıldı; sonuçlar bu dosyaya eklenecek).
