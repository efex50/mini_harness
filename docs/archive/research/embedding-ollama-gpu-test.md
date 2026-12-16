> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Ollama + iGPU üzerinde Bilge-embedding-1B gömme testi

Tarih: 2026-12-12. Ortam: Ollama 0.34.2, AMD Radeon 680M (gfx1035, RADV REMBRANDT), Vulkan.
Betikler ve ham veri: `/tmp/claude-1000/s/478209732182/scratchpad/embed-bench/` (bench.py, score.py, queries.py, corpus.py, *.json, gpu.log, cpu.log).

## 1. Kurulum (çalışan adımlar)

Sistem servisi (11434, CPU-only) değiştirilmedi. Kullanıcı seviyesinde iki ayrı sunucu açıldı:

```bash
export OLLAMA_MODELS=$HOME/models/ollama
# GPU (Vulkan)
OLLAMA_HOST=127.0.0.1:11435 OLLAMA_IGPU_ENABLE=1 OLLAMA_VULKAN=1 OLLAMA_DEBUG=1 ollama serve > gpu.log 2>&1 &
# CPU (karşılaştırma)
OLLAMA_HOST=127.0.0.1:11436 ollama serve > cpu.log 2>&1 &

# Model indirme (kimlik doğrulama gerekmedi, model gated değil)
cd ~/models/bilge
B=https://huggingface.co/rabitrabi/rabitrabi-Bilge-embedding-1B-GGUF/resolve/main
curl -fL -O $B/rabitrabi-Bilge-embedding-1B-uyumlu-Q8_0.gguf   # + LICENSE, NOTICE, README.md
echo 'FROM ./rabitrabi-Bilge-embedding-1B-uyumlu-Q8_0.gguf' > Modelfile
OLLAMA_HOST=127.0.0.1:11435 ollama create bilge-embed -f Modelfile
OLLAMA_HOST=127.0.0.1:11435 ollama pull bge-m3
OLLAMA_HOST=127.0.0.1:11435 ollama pull embeddinggemma
```

Not: Ollama'yı sandbox dışında çalıştırmak gerekti (GPU/ağ erişimi). ROCm yolu denenmedi; Vulkan ilk denemede çalıştı.

### sha256
HF API `lfs.oid`: `e8c0c99d11cf4872e6a82ee4617e6afd904d63386ae425946ab81805e2d8ddf4`
`sha256sum` sonucu: aynı. Eşleşiyor. Boyut 1353119808 bayt. Lisans: Bilge Community 1.0 (LICENSE ve NOTICE `~/models/bilge/` altında).

## 2. GPU durumu

`gpu.log`:
```
level=INFO source=types.go:32 msg="inference compute" id=0 library=Vulkan name=Vulkan0 description="AMD Radeon Graphics (RADV REMBRANDT)" type=iGPU total="16.6 GiB" available="16.5 GiB"
level=WARN source=amd.go:470 msg="dropping ROCm device — no rocblas support for gfx target" device=ROCm0 gfx_target=gfx1035 ...
load_tensors: offloaded 17/17 layers to GPU
load_tensors: Vulkan0 model buffer size = 1285.09 MiB
```
`ollama ps` (11435): `bilge-embed 2.9 GB 100% GPU ctx 4096`, `bge-m3 664 MB 100% GPU`, `embeddinggemma 673 MB 100% GPU (ctx 2048)`.
CPU sunucusu (11436): `inference compute id=cpu library=cpu`, `ollama ps`: `bilge-embed 2.7 GB 100% CPU`.
ROCm (gfx1035) rocblas desteği olmadığı için düşürüldü; HSA_OVERRIDE_GFX_VERSION denenmedi çünkü Vulkan yeterli oldu.

## 3. Sağlık kontrolü (sanity)

| Model | Boyut | cos(benzer çift) | cos(ilgisiz çift) |
|---|---|---|---|
| bilge-embed | 2048 | 0.689 | 0.033 |
| bge-m3 | 1024 | 0.764 | 0.314 |
| embeddinggemma | 768 | 0.670 | 0.120 |

Üçünde de benzer > ilgisiz. Bilge'nin ilgisiz çiftte 0.03 vermesi ayrışmayı en keskin gösteriyor. GPU ve CPU Bilge vektörleri neredeyse özdeş (cos(benzer) 0.6894 vs 0.6886).

## 4. Korpus ve soru seti

Kaynak: architecture.md, crates/*/architecture.md (9), AGENTS.md, docs/*.md (8; docs/research hariç). Başlığa (#/##/###) göre bölündü, en fazla ~1500 karakter, 40 karakterden kısa parçalar atıldı: **419 chunk, ~400 KB**. Gold chunk: dosya + başlık eşleşen tüm parçalar (bir bölümün birden çok parçası olabilir). 20 soru elle yazıldı (tablo aşağıda). Önemli sınırlama: tek yazar, 20 soru, istatistiksel güç düşük (1 soru = %5).

## 5. Sonuçlar

Retrieval (20 soru, kosinüs, 419 chunk):

| Yöntem | Dosya hit@1 | Dosya hit@5 | Dosya MRR | Chunk hit@1 | Chunk hit@5 | Chunk MRR |
|---|---|---|---|---|---|---|
| **bilge-embed (Q8_0, uyumlu)** | 0.80 | **1.00** | **0.900** | 0.70 | **0.95** | **0.831** |
| bge-m3 | 0.80 | 1.00 | 0.862 | 0.65 | 0.85 | 0.746 |
| embeddinggemma | 0.70 | 0.95 | 0.793 | 0.70 | 0.80 | 0.750 |
| TF-IDF/BM25 (Python) | 0.25 | 0.40 | 0.345 | 0.20 | 0.35 | 0.272 |

Hız (419 chunk, 16'lık batch; sorgu: 20 tek tek isteğin medyanı):

| Model | Cihaz | Korpus gömme süresi | Medyan sorgu gecikmesi | Bellek (ollama ps) |
|---|---|---|---|---|
| bilge-embed | iGPU (Vulkan) | 104.6 s | 56 ms | 2.9 GB |
| bilge-embed | CPU | 557.3 s | 181 ms | 2.7 GB |
| bge-m3 | iGPU | 78.4 s | 33 ms | 664 MB* |
| embeddinggemma | iGPU | 29.5 s | 18 ms | 673 MB* |

*`ollama ps` SIZE değeri bge-m3 ve embeddinggemma için küçük görünüyor (GGUF boyutundan düşük); bellek karşılaştırmasında yalnızca bilge'nin değeri güvenilir kabul edilmeli. Bilge'nin 2.9 GB'ı ctx 4096 KV + Vulkan compute buffer (1.3 GB) içerir.
GPU, CPU'ya göre Bilge'de ~5.3x (korpus) ve ~3.2x (sorgu) hızlı. Sorgu süreleri sıcak model, ilk istek hariç.

## 6. 20 soru ve her modelin top-1 dosyası

Sütunlar: sorgu, altın bölüm, tür, bilge, bge-m3, embeddinggemma, TF-IDF. ✓ = top-1 doğru dosya.

| # | Soru | Altın | Tür | bilge | bge-m3 | embeddinggemma | TF-IDF |
|---|---|---|---|---|---|---|---|
| 1 | Aynı oturuma iki farklı arayüzün aynı anda yazmasını engelleyen kilit nasıl çalışıyor? | `crates/repl-core/architecture.md` § SessionLock | parafraz | ✓ `crates/repl-core/architecture.md` | ✓ `crates/repl-core/architecture.md` | ✓ `crates/repl-core/architecture.md` | ✗ `AGENTS.md` |
| 2 | Worker güncelleme manifestinin imzası hangi algoritmayla doğrulanıyor, sunucu imzalama anahtarını tutuyor mu? | `crates/harness-core/architecture.md` § Update signing | ortak kelime | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✗ `docs/architecture_design.md` |
| 3 | PROXY v1 satırı en fazla kaç bayt olabilir? | `crates/harness-core/architecture.md` § PROXY protocol | ortak kelime | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✗ `AGENTS.md` |
| 4 | Zamanlanmış bir iş, sunucu çökse bile iki kez çalışmasın diye ne yapılıyor? | `crates/server/architecture.md` § Scheduler | parafraz | ✗ `docs/telegram_api_plan.md` | ✓ `crates/server/architecture.md` | ✗ `docs/design_loop_plan.md` | ✗ `docs/sql_store_architecture.md` |
| 5 | Uygulama panik yaptığında terminali eski haline getirip hatayı log deposuna yazan mekanizma hangisi? | `crates/harness-diag/architecture.md` § Panic hook | parafraz | ✓ `crates/harness-diag/architecture.md` | ✗ `crates/client/architecture.md` | ✓ `crates/harness-diag/architecture.md` | ✗ `docs/architecture_design.md` |
| 6 | Hassas yönetici işlemleri için oturumun en geç ne kadar süre önce yeniden doğrulanmış olması gerekir? | `crates/server/architecture.md` § Step-up authentication | parafraz | ✓ `crates/server/architecture.md` | ✓ `crates/server/architecture.md` | ✓ `crates/server/architecture.md` | ✗ `AGENTS.md` |
| 7 | Telegram'da onay butonuna kimler basabilir ve butonun geçerlilik süresi ne kadar? | `docs/telegram_api_plan.md` § 4.4 | apostrof | ✓ `docs/telegram_api_plan.md` | ✓ `docs/telegram_api_plan.md` | ✗ `AGENTS.md` | ✗ `AGENTS.md` |
| 8 | worker-lite neden harness-agent bağımlılığını ve PTY kodunu derlemiyor? default-features nasıl ayarlanmış? | `crates/worker-lite/architecture.md` § What is switched off | ingilizce-id | ✓ `crates/worker-lite/architecture.md` | ✓ `crates/worker-lite/architecture.md` | ✓ `crates/worker-lite/architecture.md` | ✓ `crates/worker-lite/architecture.md` |
| 9 | İlk turda yorumcular birbirinin değerlendirmesini görmeden mi çalışıyor, approve oyu serbest mi? | `docs/design_loop_plan.md` § Anti-Sycophancy | parafraz | ✓ `docs/design_loop_plan.md` | ✓ `docs/design_loop_plan.md` | ✗ `AGENTS.md` | ✗ `docs/architecture_design.md` |
| 10 | Gömülü veritabanı için neden libsql yerine rusqlite seçildi? | `docs/sql_store_architecture.md` § Motor Seçimi | ortak kelime | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` |
| 11 | Veritabanı dosyası ve WAL yan dosyaları hangi dosya izinleriyle saklanmalı? | `docs/sql_store_architecture.md` § Dosya Güvenliği | ortak kelime | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` | ✓ `docs/sql_store_architecture.md` |
| 12 | Uzak masaüstü bağlantısı için kullanıcı rızasına sunucu mu worker mı karar veriyor? | `crates/worker/architecture.md` § Desktop consent | parafraz | ✓ `crates/worker/architecture.md` | ✗ `architecture.md` | ✓ `crates/worker/architecture.md` | ✗ `docs/architecture_design.md` |
| 13 | Yeni sürüm kurulduktan sonra eski ikili yedeği ne zaman silinir, güncelleme başarısız olursa ne olur? | `crates/worker/architecture.md` § Self-update | parafraz | ✗ `docs/sql_store_architecture.md` | ✓ `crates/worker/architecture.md` | ✓ `crates/worker/architecture.md` | ✗ `docs/sql_store_architecture.md` |
| 14 | PathConfiner::resolve en fazla kaç MiB'lık dosyayı kabul ediyor ve workspace dışı yolları reddediyor mu? | `crates/repl-core/architecture.md` § PathConfiner | ingilizce-id | ✓ `crates/repl-core/architecture.md` | ✓ `crates/repl-core/architecture.md` | ✓ `crates/repl-core/architecture.md` | ✗ `AGENTS.md` |
| 15 | Plan izin modunda ajan hangi araçları çalıştırabilir? | `crates/harness-agent/architecture.md` § Permission modes | ortak kelime | ✗ `crates/worker-lite/architecture.md` | ✓ `crates/harness-agent/architecture.md` | ✓ `crates/harness-agent/architecture.md` | ✗ `docs/architecture_design.md` |
| 16 | MainAgentHub::turn neden reentrant değil, ön kontroller hangi fonksiyona konmalı? | `AGENTS.md` § Gotchas | ingilizce-id | ✓ `AGENTS.md` | ✗ `crates/server/architecture.md` | ✗ `crates/server/architecture.md` | ✓ `AGENTS.md` |
| 17 | Yanlışlıkla standart çıktıya yazılan satırlar günlük kaydına nasıl yönlendiriliyor? | `crates/harness-diag/architecture.md` § stdio_guard | parafraz | ✓ `crates/harness-diag/architecture.md` | ✓ `crates/harness-diag/architecture.md` | ✗ `docs/ui-smoke-test-plan.md` | ✗ `docs/ui-smoke-test-plan.md` |
| 18 | KVKK erişim günlüğünün zincir bütünlüğü nasıl korunuyor, varsayılan saklama süresi kaç gün? | `crates/harness-core/architecture.md` § KVKK | ortak kelime | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✓ `crates/harness-core/architecture.md` | ✗ `docs/architecture_design.md` |
| 19 | Kaydedilmiş durum dosyası bozuksa tasarım döngüsü ne yapar, tahmin eder mi? | `crates/workflow-core/architecture.md` § Persistence | parafraz | ✓ `crates/workflow-core/architecture.md` | ✗ `docs/design_loop_plan.md` | ✗ `docs/design_loop_plan.md` | ✗ `AGENTS.md` |
| 20 | Hesap profili ekleme veya silme işlemini yapay zeka ajanı yapabilir mi, yoksa yalnızca insan mı? | `AGENTS.md` § Güvenlik Değişmezleri | parafraz | ✗ `docs/ui-smoke-test-plan.md` | ✓ `AGENTS.md` | ✓ `AGENTS.md` | ✓ `AGENTS.md` |

## 7. Gözlemler

- Bilge, top-5'te hem dosya hem chunk seviyesinde en iyisi (dosya 20/20, chunk 19/20). hit@1'de bge-m3 ile eşit (dosya 0.80); avantaj MRR ve hit@5'te. Fark 20 soruda küçük, anlamlı sayılmamalı. Modelin kendi kartındaki XQuAD sonucunda bge-m3 biraz önde (%91.8 vs %89.7); bizim testte tersi çıktı, yani ikisi pratikte yakın.
- Parafraz sorularda (ortak kelime yok) TF-IDF çöktü (genelde AGENTS.md'ye düştü); üç model de büyük oranda doğru buldu. Bilge parafrazda en tutarlıydı (ör. #19 yalnızca Bilge buldu: "bozuk durum dosyası" -> Persistence).
- Apostrof: "Telegram'da" (#7) sorusunda Bilge ve bge-m3 doğru dosyayı buldu ama doğru alt bölüm yerine komşu parçayı seçtiler (chunk ✗); embeddinggemma dosyayı bile bulamadı. "MiB'lık" (#14) üç modelde de doğru çıktı. Model kartı GGUF-orijinal benzerliğinin en düşük olduğu yeri kesme işaretli cümlede bildiriyor; bu testte Bilge'ye özgü bir apostrof kaybı görülmedi (örnek az).
- İngilizce kimlik ağırlıklı sorular (#8, #14, #16): Bilge üçünde de doğru. `MainAgentHub::turn` (#16) sorusunda yalnızca Bilge ve TF-IDF doğru buldu; bge-m3 ve embeddinggemma server crate'ine düştü.
- Bilge'nin top-1 kayıpları: #4 (Scheduler, parafraz; yalnızca bge-m3 buldu), #13 (self-update; bge-m3 ve gemma buldu), #15 (Plan modu; bge-m3 ve gemma buldu, Bilge worker-lite'a gitti), #20 (hesap profili insan-only; Bilge ui-smoke-test'e gitti, diğer üçü buldu). bge-m3'ün kayıpları: #5 (panic hook), #16, #19, #17 (dosya doğru, chunk yanlış).
- Maliyet: Bilge 2048 boyut, 1.35 GB; bge-m3'ten ~1.3x yavaş korpusta, ~1.7x yavaş sorguda, embeddinggemma'dan ~3.5x yavaş korpusta. Vektör depolama bge-m3'ün 2 katı. Yine de iGPU'da 56 ms sorgu ve 419 chunk için ~105 s kabul edilebilir.
- İlk istekte model yükleme süresi ayrıca ölçülmedi (ısınma isteği yapıldı).
- embeddinggemma bağlamı 2048 (Ollama varsayılanı); 1500 karakterlik chunk'lar sığdı.

## 8. Öneri

- Türkçe ağırlıklı bilgi bankası için Bilge-embedding-1B uygun: bu küçük testte top-5 başarısı en yüksek, ilgisiz çiftleri en iyi ayırıyor, iGPU'da Vulkan ile 100% GPU çalışıyor. CPU'da da kullanılabilir ama ~5x yavaş (korpus 9 dk).
- Ancak üstünlük istatistiksel olarak kesin değil (20 soru). Karar öncesi 100+ soruluk bir set veya gerçek kullanım sorgularıyla doğrula. Yazılı hibrit arama (FTS5 + vektör) için TF-IDF'in bu setteki 0.35 dosya MRR'si, sadece anahtar kelimeye güvenilmemesi gerektiğini gösteriyor; ancak tam-kimlik sorgularında hâlâ faydalı olabilir (#16).
- Bilge kullanılırsa: sorguya "Yönerge: ... \nSorgu: " öneki, belgeye tek baştaki boşluk şart (bu testte uygulandı). Lisans (Bilge Community 1.0) ve "Built with Bilge" atıf şartı uygulamada ele alınmalı; GGUF resmi olmayan dönüşüm.
- Hız öncelikliyse embeddinggemma (en hızlı, 29 s) ama top-5 kalitesi en düşük; bge-m3 orta yol ve lisansı serbest.
- Ollama notu: sistem servisi iGPU'yu `OLLAMA_IGPU_ENABLE=1` olmadan düşürüyor; kalıcı çözüm için sistem servis ortamına `OLLAMA_IGPU_ENABLE=1` ve `OLLAMA_VULKAN=1` eklemek root gerektirir (yapılmadı).

## 9. Temizlik

Başlattığım 11435 ve 11436 sunucuları PID ile durduruldu. Modeller `~/models/ollama` ve `~/models/bilge` altında duruyor. Sistem servisine (11434) dokunulmadı.
