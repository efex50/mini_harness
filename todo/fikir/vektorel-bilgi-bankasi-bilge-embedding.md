# Vektörel Bilgi Bankası: Bilge-embedding-1B + Karma (FTS5 + Vektör) Arama — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-12
- **İlgili:** `todo/açık/yeni-dokumantasyon-semasi.md` (API.md / ARCHITECTURE.md aramaları), `todo/fikir/modul-karti-ve-sub-manager-hafizasi.md`

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden model indirme, konteyner, şema değişikliği veya bağımlılık ekleme yapılmaz. Model gated: lisans kabulü ve HF token **yalnızca insan** tarafından yapılır/tutulur; token ajanlara verilmez.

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
| GPU | Radeon 680M (RDNA2 iGPU, Vulkan 1.4 / RADV) | ROCm resmi destek yok (`HSA_OVERRIDE_GFX_VERSION=10.3.0` ile belki); başlangıçta CPU |
| Disk | 371 GB boş | sorun yok |

Tahmini hız (CPU, hesap — **ölçülmedi**): sorgu (~30 token) ~0.1–0.3 sn; 512-token parça ~5–10 sn → bugünkü mimari dokümanları (~233 KiB, ~120 parça) ilk indeks ~10–20 dk, sonrası `sha256` ile yalnız değişenler.

## Taslak Tasarım

- **Depolama:** aynı `kb.db`; `wiki_chunks(page_id, ord, text, sha256)` + `wiki_embeddings(chunk_id, model, dim, vec BLOB)` (f32 8 KiB / int8 2 KiB). Model adı + sürüm saklanır; model değişirse yeniden indeks.
- **Arama:** bu ölçekte (proje ≤ 256 sayfa, birkaç bin parça) Rust'ta brute-force kosinüs (ms); büyürse `sqlite-vec`.
- **Karma sıralama:** FTS5 BM25 + vektör → Reciprocal Rank Fusion; proje / `kind` filtreleri korunur; sonuçlar yine `<data source="knowledge">` sınırında.
- **Çıkarım servisi:** rootless podman, sentence-transformers CPU, yalnızca loopback `/embed` HTTP ucu; model ağırlıkları salt-okunur volume. mini_harness yazma/arama anında çağırır; **servis yoksa FTS5-only** (fail-open arama, indeks kuyruğu sonra tamamlanır). Rust içine gömme (ONNX/`ort`) özel kod yüzünden riskli; llama.cpp/GGUF uyumu belirsiz.
- **Parçalama:** Markdown başlıklarına göre (mevcut `chunk.rs` / `split_markdown`), ~512–1024 token, başlık yolu parçaya önek.
- **Güvenlik:** gömülecek metin zaten `sanitize_text` + `redact_secrets` sonrası KB içeriği; servis ağa kapalı; HF token sunucu ajanlarının erişemeyeceği yerde (ideal: insan modeli önceden indirir, servis offline çalışır).
- **Hızlı FTS iyileştirmeleri (vektörden bağımsız, küçük):** 0 sonuçta OR moduna düşüş, terim sonuna `*` önek, tanımlayıcılar için `trigram` tokenizer'lı ikincil indeks.

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] İnsan: HF'de lisansı kabul et, modeli indir (`huggingface-cli download BILGEM-AI/Bilge-embedding-1B`) veya token'ı yalnız insanın okuyabileceği dosyaya koy.
- [ ] Deneme: konteynerde servis + bu repo dokümanlarıyla gerçek hız ölçümü (sorgu, parça, toplam indeks süresi, RAM).
- [ ] Değerlendirme: 10–20 Türkçe + teknik sorgu setiyle FTS5-only vs karma (hit@5, MRR); İngilizce/kod tanımlayıcı sorguları ayrıca.
- [ ] Tasarım kesinleştirme (şema, parçalama, RRF ağırlıkları, fallback) → `yeni-dokumantasyon-semasi` ile birlikte uygulama.
