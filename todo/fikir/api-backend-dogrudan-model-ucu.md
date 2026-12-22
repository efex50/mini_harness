# API Backend: Modele Doğrudan HTTP API ile Bağlanma — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-22
- **İlgili:** `todo/fikir/vektorel-bilgi-bankasi-bilge-embedding.md` (aynı "URL ile dinamik uç" yaklaşımı), `todo/fikir/luna-judge-katmani.md`, `docs/agents/genisletme-tarifleri.md` §4

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden tasarım, kodlama veya bağımlılık ekleme yapılmaz.

## Bağlam

Kullanıcı isteği (2026-12-22): ACP backend'lerinin yanına, modeli doğrudan API'den alan bir backend eklensin.

Bugün kayıtlı backend'lerin hepsi (`register_backends!`: agy, gemini, claude, claude-adapter, opencode, codex) ayrı bir ajan CLI'ı başlatıp onunla ACP konuşur. API'den gelen bir model için araya opencode gibi bir CLI girmek zorunda. Yeni backend, verilen bir URL'deki modeli (yerel Ollama / `llama-server` veya uzak API) harness'ın içinden kullanır.

## Taslak (kesinleşmedi)

- **Asıl iş:** API yalnız model cevabı verir; bugün CLI'ların yaptığı ajan döngüsünü (araç çağrısı → sonuç → devam, geçmiş, bağlam sıkıştırma, iptal, akış) harness'ın üstlenmesi gerekir.
- **Yerleşim seçeneği:** döngüyü, stdio üzerinden ACP konuşan küçük bir yerleşik süreç olarak yazmak. Havuz, izin, araç ve olay yolları böylece aynı kalabilir.
- **Protokol:** önce OpenAI uyumlu `/v1/chat/completions` (Ollama, `llama-server`, vLLM ve birçok uzak sağlayıcı); gerekirse sonra Anthropic Messages.
- **Ayar:** isimli uçlar (`url`, `model`, bağlam boyu, araç desteği, `api_key_file`); rol adayı olarak seçilebilmeli.
- **İlk aday kullanım:** araçsız, tek atımlık işler (hata raporu judge'ı, özetleme). Ajan döngüsü gerektirmediği için küçük bir ilk adım olur.

## Güvenlik Notları

- API anahtarı yalnız dosya yoluyla verilir; değer config, log, audit, SSE veya `argv`'ye yazılmaz. Anahtar ve uç ekleme/değiştirme insan-only.
- Varsayılan yalnız loopback; uzak uç açık onay ister, çünkü proje içeriği oraya gider.
- Abonelik OAuth token'ları (Claude, ChatGPT) bu yolla **asla** kullanılmaz; yalnız gerçek API anahtarı.
- Araçlar mevcut izin, `WorkspaceGuard` ve sandbox yollarından geçer; yeni bir kestirme açılmaz.

## Açık Sorular

- Hedef yerel modeller mi, uzak API'ler mi, ikisi de mi?
- opencode'un özel sağlayıcı ayarı ihtiyacı zaten karşılıyor mu? (Önce bu denenmeli.)
- Kullanım başına ücretli uçlarda harcama sınırı ve kota router'ı ile ilişki.
- Yerel modeller bu donanımda (Radeon 680M) araç çağrısını yeterince güvenilir ve hızlı yapıyor mu?

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] opencode + özel uç ile mevcut durumu dene, eksikleri yaz.
- [ ] Kapsamı seç: yalnız tek atımlık işler / tam ajan döngüsü.
- [ ] Tasarım belgesi, ardından küçük dilimler.
