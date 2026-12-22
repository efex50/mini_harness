# API Backend: Modele Doğrudan HTTP API ile Bağlanma — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-22
- **İlgili:** `todo/fikir/vektorel-bilgi-bankasi-bilge-embedding.md` (aynı "URL ile dinamik uç" yaklaşımı), `todo/fikir/luna-judge-katmani.md`, `docs/agents/genisletme-tarifleri.md` §4

> **⚠️ ONAYSIZ BAŞLAMA:** Kullanıcı açıkça onay vermeden tasarım, kodlama veya bağımlılık ekleme yapılmaz.

## Bağlam

Kullanıcı isteği (2026-12-22): ACP backend'lerinin yanına, modeli doğrudan API'den alan bir backend eklensin.

Bugün kayıtlı backend'lerin hepsi (`register_backends!`: agy, gemini, claude, claude-adapter, opencode, codex) ayrı bir ajan CLI'ı başlatıp onunla ACP konuşur. Yerel bir model için araya opencode girmek zorunda. Yeni backend, yerel bir uçtaki modeli (Ollama, `llama-server` vb.) harness'ın içinden, opencode olmadan çağırır.

Kullanıcının gerekçesi (opencode neden aradan çıkmalı):
- Ağır; her ajan için ek süreç ve yük.
- Tek hata noktası: opencode bozulursa yerel modellerin hepsi gider.
- Kendi ayarları var; iki yerde ayar yönetmek karmaşa yaratıyor.

Araçlar, izinler, sandbox ve worker'larda çalıştırma zaten harness'ta; bunlar yeniden yazılmaz.

## Taslak (kesinleşmedi)

- **Eksik parça:** yalnız model ile araçlar arasındaki döngü: modele istek at, araç çağrısını mevcut araç yoluna ver, sonucu modele geri gönder, bitene kadar sürdür. Yanında oturum geçmişi, bağlam sınırında sıkıştırma, akış ve iptal.
- **Yerleşim seçeneği:** döngüyü, stdio üzerinden ACP konuşan küçük bir yerleşik süreç olarak yazmak. Havuz, izin, araç ve olay yolları böylece aynı kalabilir.
- **Protokol:** önce OpenAI uyumlu `/v1/chat/completions` (Ollama ve `llama-server` ikisi de sunuyor).
- **Ayar:** tek yer harness ayarları; isimli uçlar (`url`, `model`, bağlam boyu, araç desteği, `api_key_file`); rol adayı olarak seçilebilmeli.
- **İlk aday kullanım:** araçsız, tek atımlık işler (hata raporu judge'ı, özetleme). Ajan döngüsü gerektirmediği için küçük bir ilk adım olur.

## Güvenlik Notları

- API anahtarı yalnız dosya yoluyla verilir; değer config, log, audit, SSE veya `argv`'ye yazılmaz. Anahtar ve uç ekleme/değiştirme insan-only.
- Kapsam yerel uçlar: varsayılan yalnız loopback. Loopback dışı adres açık onay ister, çünkü proje içeriği oraya gider.
- Abonelik OAuth token'ları (Claude, ChatGPT) bu yolla **asla** kullanılmaz; yalnız gerçek API anahtarı.
- Araçlar mevcut izin, `WorkspaceGuard` ve sandbox yollarından geçer; yeni bir kestirme açılmaz.

## Açık Sorular

- Uç worker'ın makinesinde mi, sunucuda mı aranmalı? (Yerel model her worker'da olmayabilir.)
- Aynı GPU'yu paylaşan ajanlar için eşzamanlılık sınırı ve sıra.
- DeepSeek bugün opencode üzerinden geliyor; opencode tamamen kalkacaksa o da bu yola mı taşınır?
- Yerel modeller bu donanımda (Radeon 680M) araç çağrısını yeterince güvenilir ve hızlı yapıyor mu?

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] Yerel modellerin araç çağırma güvenilirliğini ve hızını bu makinede ölç.
- [ ] Önce araçsız tek atımlık yol, sonra tam ajan döngüsü.
- [ ] Tasarım belgesi, ardından küçük dilimler.
