# Vektörel Bilgi Bankası: Bilge-embedding-1B + Karma (FTS5 + Vektör) Arama — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-12
- **İlgili:** `todo/biten/yeni-dokumantasyon-semasi.md` (API.md / ARCHITECTURE.md aramaları), `todo/fikir/modul-karti-ve-sub-manager-hafizasi.md`

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden şema değişikliği, kodlama veya bağımlılık ekleme yapılmaz. (Model indirme ve deneme kullanıcı onayıyla 2026-12-12'de yapıldı — aşağıya bak.) Orijinal model gated; HF token gerekirse **yalnızca insan** tutar, ajanlara verilmez.

## Bağlam

Bugünkü arama: `crates/server/src/knowledge/store.rs:1040` — SQLite FTS5 (`rusqlite 0.32.1` bundled, `knowledge/kb.db`), `unicode61 remove_diacritics 2` + Türkçe ı/İ katlama, BM25 (başlık ×5, gövde ×1), en fazla 50 sonuç. `sanitize_fts_query` (`knowledge/sanitize.rs:293`) her terimi tırnaklar ve boşlukla birleştirir.

Gözlenen sınırlar (koddan çıkarım, canlı doğrulanmadı):
- **Tüm terimler eşleşmek zorunda** (FTS5 örtük AND) → Türkçe ekler yüzünden ("`ToolCallParams` alanları") sıfır sonuç riski.
- Önek eşleşmesi / kök çözümleme yok ("token" ≠ "tokens").
- `CamelCase` tek token kalır (`toolcallparams`); `Params` araması bulmaz. `snake_case` parçalanır.
- Anlamsal arama yok.

## Model: [BILGEM-AI/Bilge-embedding-1B](https://huggingface.co/BILGEM-AI/Bilge-embedding-1B)

- BİLGE-1B decoder'dan çift yönlü (bidirectional) embedding modeli; 1.27B parametre, BF16 ~2.5 GB; **2048 boyut** (Matryoshka yok); girdi ≤ 8192 token (eğitim 2048).
- TR-MTEB ortalama **68.22 (1.)**; retrieval **60.86** (Nemotron-8B 63.82, F2LLM-14B 62.34 — 6–11× büyük modeller).
- Instruction-aware: sorgu tarafına talimat (`prompt_name="query"`), belgeler talimatsız. İndeks/sorgu tutarlılığı şart.
- İngilizce ve kod ikincil → tanımlayıcı aramalarında FTS5 gerekli kalır.
- `trust_remote_code=True` (`modeling_llama_bidirect.py`), sentence-transformers.
- Lisans: **Bilge Community 1.0** (Apache-2.0 + ek şartlar: kabul edilebilir kullanım, atıf, marka/isim politikası). Gated erişim.

## Sunucu (efeserver) Uygunluğu

| | Değer | Değerlendirme |
|---|---|---|
| CPU | Ryzen 9 6900HX, 8C/16T, AVX2 (AVX-512 yok) | yeterli |
| RAM | 29 GB (≈19 GB boş) | çıkarım 3–6 GB |
| GPU | Radeon 680M (RDNA2 iGPU, gfx1035, Vulkan 1.4 / RADV) | **Ollama Vulkan ile çalışıyor** (`OLLAMA_IGPU_ENABLE=1`); ROCm `gfx1035` için düşürülüyor |
| Disk | 371 GB boş | sorun yok |

İlk tahmin (CPU, 10–20 dk indeks) yerine gerçek ölçüm aşağıda.

## Deneme Sonucu (2026-12-12) — Karar: Ollama + Bilge "uyumlu" Q8_0 + Vulkan

Tam rapor: `docs/archive/research/embedding-ollama-gpu-test.md`.

- Model: [rabitrabi/rabitrabi-Bilge-embedding-1B-GGUF](https://huggingface.co/rabitrabi/rabitrabi-Bilge-embedding-1B-GGUF) → `rabitrabi-Bilge-embedding-1B-uyumlu-Q8_0.gguf` (1.35 GB, gayriresmî dönüşüm, stok ollama/llama.cpp ile çalışır; yamalı sürüme gerek yok). sha256 HF LFS oid ile eşleşti. `~/models/bilge/` (LICENSE/NOTICE yanında), ollama modelleri `~/models/ollama`.
- GPU: `library=Vulkan name=Vulkan0 (RADV REMBRANDT)`, `offloaded 17/17 layers to GPU`, `ollama ps` → `100% GPU`.
- Prompt biçimi (Bilge): sorgu `"Yönerge: Bir soru verildiğinde, soruyu yanıtlayan pasajları getirin\nSorgu: <q>"`, belge başında tek boşluk.

Arama (bu repo dokümanları, 419 parça, 20 Türkçe soru — küçük örneklem, 1 soru = 5 puan):

| Yöntem | Dosya hit@1 | Dosya hit@5 | Parça hit@1 | Parça MRR |
|---|---|---|---|---|
| bilge-embed | 0.80 | 1.00 | 0.70 | 0.831 |
| bge-m3 | 0.80 | 1.00 | 0.65 | 0.746 |
| embeddinggemma | 0.70 | 0.95 | 0.70 | 0.750 |
| TF-IDF (FTS benzeri) | 0.25 | 0.40 | 0.20 | 0.272 |

Hız (16 parça/istek):

| Model | Cihaz | Korpus | Sorgu (medyan) | Bellek |
|---|---|---|---|---|
| bilge-embed | GPU | 105 sn | 56 ms | 2.9 GB |
| bilge-embed | CPU | 557 sn | 181 ms | 2.7 GB |
| bge-m3 | GPU | 78 sn | 33 ms | — |
| embeddinggemma | GPU | 30 sn | 18 ms | — |

Sonuç: Asıl kazanç vektör vs kelime aramasında; Bilge, bge-m3'ün biraz önünde (istatistiksel olarak kesin değil) ve kod tanımlayıcılı sorularda (`MainAgentHub::turn`) tek doğru bulan. Podman/sentence-transformers servisine gerek yok → mevcut ollama kullanılır.

## Taslak Tasarım

- **Depolama:** aynı `kb.db`; `wiki_chunks(page_id, ord, text, sha256)` + `wiki_embeddings(chunk_id, model, dim, vec BLOB)` (f32 8 KiB / int8 2 KiB). Model adı + sürüm saklanır; model değişirse yeniden indeks.
- **Arama:** bu ölçekte (proje ≤ 256 sayfa, birkaç bin parça) Rust'ta brute-force kosinüs (ms); büyürse `sqlite-vec`.
- **Karma sıralama:** FTS5 BM25 + vektör → Reciprocal Rank Fusion; proje / `kind` filtreleri korunur; sonuçlar yine `<data source="knowledge">` sınırında.
- **Çıkarım servisi:** ~~rootless podman + sentence-transformers~~ → **dışarıdaki bir HTTP embedding ucu** (varsayılan: yerel ollama, Vulkan GPU). mini_harness modele gömülü değildir; **servis yoksa FTS5-only** (fail-open arama, indeks kuyruğu sonra tamamlanır).
- **Dinamik/ayarlanabilir uç (kullanıcı kararı):** embedding modeli **URL ile** dinamik alınır; sonradan ayardan veya komutla kolayca değiştirilebilir. Önerilen yapı:
  - `serve.toml`:
    ```toml
    [knowledge.embedding]
    enabled  = true
    api      = "ollama"            # "ollama" (/api/embed) | "openai" (/v1/embeddings: llama-server, vLLM, TEI, uzak API)
    url      = "http://127.0.0.1:11434"
    model    = "bilge-embed"
    query_prefix = "Yönerge: Bir soru verildiğinde, soruyu yanıtlayan pasajları getirin\nSorgu: "
    doc_prefix   = " "
    batch    = 16
    timeout_secs = 30
    # api_key_file = "..."         # uzak API gerekirse: yalnız dosya yolu, değer asla config/log'a yazılmaz
    ```
  - Hazır ön ayarlar (`preset = "bilge" | "bge-m3" | "embeddinggemma"`) prefix'leri otomatik doldurur; elle verilen alanlar ön ayarı ezer.
  - CLI: `mini_harness kb embed show` · `mini_harness kb embed set --url … --model … [--api openai] [--preset …]` · `mini_harness kb embed test` (boyut + örnek benzerlik + gecikme) · `mini_harness kb reindex [--project …]`. Değişiklik restart gerektirmeden canlı uygulanır (Admin bearer HTTP veya step-up onaylı Telegram Admin üzerinden de; LLM/MainAgent değiştiremez — dışarı veri gönderen uç değişimi insan-only).
  - Her vektör satırı `(api, model, dim, prefix_hash)` kimliği taşır; aktif kimlikle uyuşmayan vektörler aramada yok sayılır ve arka planda yeniden indekslenir (model değişince karışık uzay oluşmaz). Boyut ilk `test`/istekte otomatik öğrenilir.
  - Güvenlik: varsayılan yalnız loopback; loopback dışı URL için açık onay bayrağı (`allow_remote = true`) çünkü KB metni o uca gider. Tüm metin `redact_secrets` sonrası gönderilir; anahtar değerleri asla audit/SSE/log'a yazılmaz.
- **Parçalama:** Markdown başlıklarına göre (mevcut `chunk.rs` / `split_markdown`), ~512–1024 token, başlık yolu parçaya önek.
- **Güvenlik:** gömülecek metin zaten `sanitize_text` + `redact_secrets` sonrası KB içeriği; servis ağa kapalı; HF token sunucu ajanlarının erişemeyeceği yerde (ideal: insan modeli önceden indirir, servis offline çalışır).
- **Hızlı FTS iyileştirmeleri (vektörden bağımsız, küçük):** 0 sonuçta OR moduna düşüş, terim sonuna `*` önek, tanımlayıcılar için `trigram` tokenizer'lı ikincil indeks.

## Yapılacaklar (Yalnızca Onay Sonrası)

- [x] Model indirme + ollama'ya yükleme (`bilge-embed`, `bge-m3`, `embeddinggemma`) — 2026-12-12.
- [x] Gerçek hız ölçümü (GPU/CPU) ve 20 soruluk karşılaştırma — `docs/archive/research/embedding-ollama-gpu-test.md`.
- [ ] İnsan (sudo): sistem ollama servisine `Environment="OLLAMA_IGPU_ENABLE=1"` ekle (veya kullanıcı düzeyinde ollama servisi, `OLLAMA_MODELS=~/models/ollama`); modeller şu an yalnız `~/models/ollama`'da, sistem servisinde (11434) yok.
- [ ] 100+ soruluk genişletilmiş değerlendirme; FTS5-only vs vektör vs karma (RRF).
- [ ] Tasarım kesinleştirme (şema, parçalama, RRF ağırlıkları, fallback, `[knowledge.embedding]` ayar/CLI yüzeyi) → `yeni-dokumantasyon-semasi` ile birlikte uygulama.
