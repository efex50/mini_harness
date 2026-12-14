> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# `agy` (`gemini-4-neon` / `gemini-4-hydrogen`) ve Diğer Backend'lere Dosya ve Medya Girdisi Araştırması

Bu rapor, `mini_harness` üzerinden `agy` ajanlarına (`gemini-4-neon` / `gemini-4-hydrogen`) ve diğer ACP backend'lerine görsel, GIF, ses, video, PDF ve genel dosyaların nasıl ulaştığını kaynak kod kanıtlarıyla (`path:line`) belgeler.

---

## 1. ACP `session/prompt` İçerik Blokları, `promptCapabilities`, Boyut Sınırları ve MIME İşleme

### 1.1. Prompt Bloklarının Oluşturulması ve Gönderilmesi
`mini_harness` içinde ACP `session/prompt` isteği `prompt_params(session_id, text)` ile başlatılır; başlangıçta tek bir `{"type": "text", "text": ...}` bloğu içerir (`crates/harness-agent/src/acp/types.rs:703-711`). Ek medya blokları (`attachments`) şu noktalarda `params["prompt"]` dizisine eklenir:

1. **Oneshot akışı (`crates/harness-agent/src/oneshot.rs:47, 470-478`):** `OneshotRequest.attachments: Vec<Value>`, `converse()` üzerinden `AcpSession::prompt_with_blocks()` metoduna iletilir. `AcpSession::send_prompt()` (`crates/harness-agent/src/acp/mod.rs:1607-1613`) bu blokları `params["prompt"]` dizisinin sonuna ekler (`prompt.extend(blocks)`).
2. **Admin / Main Agent oturumu (`crates/server/src/admin/agent/session.rs:215-217, 548, 641-644`):** `AdminAgent::set_attachments(&self, blocks: Vec<Value>)` ile tek-turluk ekler kaydedilir; `MainAgentHub::prompt_from_telegram()` (`crates/server/src/main_agent/mod.rs:1012, 1022`) bu metodu çağırır. Tur başladığında `session.rs:548` ekleri `std::mem::take` ile alır ve `session.rs:643`'te `blocks.extend(attachments.iter().cloned())` ile `session/prompt` isteğine ekler.
3. **Telegram medya dönüştürücüsü (`crates/server/src/telegram/media.rs:424-434`):** `content_block(mime, name, bytes)` fonksiyonu base64 (`b64_encode`) kodlu üç tip ACP bloğu üretir:
   - `image/*` → `{"type": "image", "mimeType": mime, "data": data}`
   - `audio/*` → `{"type": "audio", "mimeType": mime, "data": data}`
   - Diğerleri (ör. `application/pdf`, `video/mp4`) → `{"type": "resource", "resource": {"uri": "file:///{name}", "mimeType": mime, "blob": data}}`
   - Not: `resource_link` bloğu kod tabanında üretilmemektedir.

### 1.2. `promptCapabilities` ve Backend Sınıflandırması
Sunucu tarafında `AdminAgent` (`crates/server/src/admin/agent/session.rs:785-787, 905`), `initialize` yanıtındaki `/agentCapabilities/promptCapabilities` alanını saklar ve Telegram dispatcher'ı (`crates/server/src/telegram/dispatch.rs:1563-1567`) bunu `MediaCapabilities::for_agent(backend, model, capabilities)` (`crates/harness-agent/src/capabilities.rs:81-98`) ile kesiştirir:

- **Model/Backend varsayılanları (`capabilities.rs:20-78`):**
  - `BackendPreset::Gemini`, `BackendPreset::Agy` veya `gemini*` modelleri → `image: true, audio: true, video: true, pdf: true`
  - `Claude`, `ClaudeAdapter`, `claude*`, `opus`, `sonnet`, `haiku`, `gpt-4o`, `gpt-5`, `o3`, `o4` → `image: true, audio: false, video: false, pdf: true`
  - `-vl` / `vision` → `image: true`, diğerleri `false`
  - `deepseek*`, `big-pickle`, diğerleri → tümü `false`
- **ACP `promptCapabilities` kesişimi (`capabilities.rs:81-90`):**
  - `image`: `self.image && caps.image`
  - `audio`: `self.audio && caps.audio`
  - `video`: `self.video && (caps.video || caps.embeddedContext)`
  - `pdf`: `self.pdf && caps.embeddedContext`
- **Gerçek `agy acp` `initialize` yanıtı (`crates/harness-agent/src/acp/types.rs:1768-1777` ve `AGENTS.md:103`):**
  `agy acp` tipik olarak `{"embeddedContext": true, "image": true}` bildirir (`audio` yok/`false`). Bu nedenle `MediaCapabilities::for_agent(Agy, ...)` sonucunda `image = true`, `pdf = true`, `video = true` (çünkü `embeddedContext = true`), ancak `audio = false` çıkar.

### 1.3. Boyut Sınırları ve MIME İşleme
- **Telegram indirme sınırı:** `MAX_DOWNLOAD_BYTES = 20 * 1024 * 1024` (20 MiB) (`crates/server/src/telegram/client.rs:31`, `media.rs:648`).
- **Native inline ACP blok sınırı:** `MAX_NATIVE_INLINE_BYTES = 10 * 1024 * 1024` (10 MiB) (`crates/server/src/telegram/media.rs:831, 842`). 10 MiB üzerindeki dosyalar native blok olarak gönderilmez, `media_reader` yapılandırılmışsa reader'a düşer.
- **Düz metin `document` sınırı:** `MAX_TEXT_BYTES = 64 * 1024` (64 KiB) (`media.rs:25, 726`).
- **MIME tespiti (`sniff`, `media.rs:247-278`):** Göndericinin beyan ettiği MIME türüne güvenilmez; yalnızca magic-byte kontrolü yapılır: `image/png`, `image/jpeg`, `image/gif`, `image/webp`, `application/pdf`, `audio/ogg`, `audio/wav`, `audio/flac`, `audio/mpeg`, ve `ftyp` kutusu üzerinden `video/mp4` / `audio/mp4` (`sniff_mp4`). **`video/webm` (EBML) magic-byte listesinde yoktur**; bu nedenle `.webm` dosyaları `application/octet-stream` olarak sınıflanır.

---

## 2. Ses (ve Dosya Bağlama) Workaround'u: İzole Geçici Dizinde `agy` Native Dosya Okuma Aracı

`agy acp` `promptCapabilities.audio = false` bildirdiği için inline `{"type": "audio", ...}` bloklarını yoksayar (`AGENTS.md:103`). Bu nedenle `crates/server/src/telegram/media.rs:485-487, 594-608` içinde özel bir **dosya tabanlı ses okuyucu** mekanizması uygulanmıştır:

1. **Tetikleme koşulu (`media.rs:485-487`):** `uses_agy_file_audio_reader(target.backend, mime)` yalnızca `BackendPreset::Agy` ve `mime.starts_with("audio/")` olduğunda `true` döner.
2. **İzole `0700` geçici dizin (`media.rs:594-600`):** `<data_dir>/telegram_media/reader/audio-<random_hex(8)>` dizini `0o700` izinle oluşturulur (`ensure_private_dir`), `TempDirGuard` ile çıkışta otomatik silinir. Ses baytları `voice.<ext>` (`ogg`, `mp3`, `wav`, `m4a`, `flac`) adıyla `0o600` izinle diske yazılır (`write_private_file`).
3. **Çalışma alanı ve izinler (`media.rs:601-608`):**
   - `WorkspaceGuard::new(temp_dir, false)` ile ajanın çalışma alanı yalnızca bu geçici dizinle sınırlandırılır (`allow_outside = false`).
   - `OneshotRequest::new(prompt, vec![target])` oluşturulur; `prompt` içinde doğrudan dosya yolu verilir: `"Listen to the audio file at <path>. ..."` (`media.rs:511-514`).
   - `request.allow_agent_tools = true` ve `request.plan_mode = true` ayarlanır (`media.rs:604-605`).
   - `request.toolset = None` ve `request.attachments = Vec::new()` bırakılır (`media.rs:606-607`).
4. **Neden çalışıyor?** `allow_agent_tools = true` sayesinde `agy` kendi yerleşik `read_file` aracını (ACP `fs/readTextFile` veya yerel araç) kullanabilir; `plan_mode = true` ise yazma/düzenleme araçlarını kısıtlayarak salt-okunur transkripsiyon sağlar.
5. **Diğer medya türleri:** Bu mekanizma şu an kodda **yalnızca `audio/*` + `BackendPreset::Agy`** için aktiftir (`media.rs:485-487`). Ancak aynı desen (dosyayı geçici/erişilebilir dizine koyup yolunu prompt'ta vermek + `allow_agent_tools = true`), `agy`'nin yerleşik `read_file` aracının okuyabildiği GIF, ses veya video gibi dosyalar için de genel bir "dosya bağlama" yöntemi olarak çalışabilir.

---

## 3. Giriş Noktaları × Medya Türü × Mekanizma × Sınırlar

| Giriş Noktası | Desteklenen Medya / Dosya | Mekanizma | Sınırlar & Notlar |
|---|---|---|---|
| **Telegram** (`crates/server/src/telegram/media.rs`) | `photo`, `voice`, `audio`, `animation` (GIF), `video`, `video_note`, `document` (PDF, metin, vb.) | Magic-byte `sniff` → ≤10 MiB ve `MediaCapabilities` destekliyorsa native ACP bloğu (`image`/`audio`/`resource`); değilse `media_reader` (`agy` ses için izole `0700` dizin + `allow_agent_tools=true, plan_mode=true`); düz metin `document` `<data>` bloğu olarak. | İndirme ≤20 MiB (`MAX_DOWNLOAD_BYTES`), inline ACP ≤10 MiB (`MAX_NATIVE_INLINE_BYTES`), düz metin ≤64 KiB. `animation`/`video` için `caps.video=true` ise video bloğu gider, değilse thumbnail + `[Silent GIF/video attachment]` notu eklenir. |
| **Web Admin** (`web/src/`, `crates/server/src/admin/api/`) | Yok (yalnızca metin prompt) | Dosya yükleme / `FileReader` / multipart / `attachments` desteği yok. | `set_attachments` yalnızca `MainAgentHub::prompt_from_telegram` tarafından çağrılır (`main_agent/mod.rs:1012`). |
| **CLI** (`crates/client/src/main.rs`) | Yok (yalnızca metin `-p`) | `--attach` veya benzeri bir medya/dosya ekleme bayrağı yok. | Ajan dosya okuyacaksa çalışma alanı içindeki dosya yolunu prompt metninde belirtmek gerekir. |
| **`subagent` MCP aracı & `advise`** (`crates/harness-agent/src/tools/subagent.rs`) | Yok (yalnızca metin `prompt`) | `attachments` parametresi yok; alt ajanlar yalnızca metin prompt alır. | Çalışma alanı içindeki dosyaları `read` MCP aracıyla okuyabilirler. |
| **Handoffs / Middle Manager / Fleet Worker** (`crates/server/src/fleet/`) | Yok (yalnızca metin görev) | `attachments` alanı yok. | Dosya yolları metin olarak aktarılır. |

---

## 4. Video Özelinde Durum (`mp4` / `webm`) ve 30–60 sn Ekran Kaydı

### 4.1. Bugün `.mp4` / `.webm` `agy`'ye Ulaşabiliyor mu?
- **`.mp4` (Telegram üzerinden):** `sniff_mp4` (`media.rs:220`) `video/mp4` olarak tanır. `agy` `embeddedContext: true` bildirdiği için `capabilities.rs:85-87` `caps.video = true` hesaplar. Dosya ≤10 MiB ise `media.rs:694-699` dosyayı `{"type": "resource", "resource": {"uri": "file:///...", "mimeType": "video/mp4", "blob": "<base64>"}}` bloğu olarak gönderir. **Ancak** `agy acp`'nin `resource` bloğundaki `video/mp4` `blob`'unu gerçekten işleyip işlemediği canlı testle **doğrulanmamıştır (unverified)**.
- **`.webm` (Telegram üzerinden):** `sniff()` (`media.rs:247-278`) EBML/WebM imzasını tanımaz; `application/octet-stream` döner ve video olarak işlenmez.
- **CLI / Web / Subagent:** Doğrudan medya eki gönderilemez.

### 4.2. 30–60 sn Ekran Kaydını `neon`/`hydrogen`'a Vermenin En Temiz Yolu
30–60 saniyelik bir ekran kaydı genellikle 10 MiB'yi aşabilir (veya inline `resource` bloğu `agy` tarafından yoksayılabilir). En temiz yol:
1. Kaydı `.mp4` olarak diske (çalışma alanı veya izinli geçici dizin) koyup `agy`'ye **`allow_agent_tools = true`** (ve gerekiyorsa `plan_mode = true`) ile **yerel dosya yolunu** vererek kendi `read_file` aracını kullanmasını sağlamak (ses workaround'u ile aynı desen).
2. Alternatif olarak, boyut ≤10 MiB ise `embeddedContext` `resource` bloğu (`video/mp4`) davranışını canlı doğrulamak.

### 4.3. Host Üzerinde Çalıştırılacak Canlı Doğrulama Deneyleri
1. **Inline `resource` (`video/mp4`) testi:** 10 MiB altı kısa bir `.mp4` dosyasını Telegram üzerinden `agy` (`gemini-4-neon` veya `gemini-4-hydrogen`) aktifken gönderin; ajanın videonun içeriğini (ör. ekrandaki yazıyı/hareketi) doğru tarif edip etmediğini gözlemleyin.
2. **Native `read_file` ile `.mp4` / `.webm` testi:**
   ```bash
   mini_harness --backend agy --model gemini-4-neon --allow-agent-tools --plan-mode \
     -p "Read and describe the video file at /tmp/test_recording.mp4"
   ```
   (Aynı komutu `/tmp/test_recording.webm` ile tekrarlayın; `agy`'nin yerleşik `read_file` aracının hangi video formatlarını ve boyutlarını kabul ettiğini doğrulayın.)

---

## 5. Tespit Edilen Boşluklar ve Minimal Değişiklik Önerileri (Uygulanmadı)

1. **`video/webm` magic-byte eksikliği (`crates/server/src/telegram/media.rs:247-278`):** `0x1A 0x45 0xDF 0xA3` (EBML) kontrolü eklenerek `.webm` dosyalarının `video/webm` olarak tanınması.
2. **`video_note` dalı (`media.rs:676`):** `matches!(media.kind, "animation" | "video")` kontrolüne `"video_note"` eklenerek yuvarlak video mesajlarının da aynı video/thumbnail yolundan geçmesi.
3. **CLI `--attach` ve Web Admin dosya yükleme:** `AdminAgent::set_attachments` ve `OneshotRequest.attachments` altyapısı zaten mevcut; CLI (`mini_harness -p --attach <path>`) ve Web Admin UI için küçük birer dosya-ekleme köprüsü eklenebilir.
4. **Agy video fallback:** Eğer canlı deneyde `agy` `resource` bloğundaki `video/mp4`'ü yoksayıyorsa, `uses_agy_file_audio_reader` benzeri bir `uses_agy_file_media_reader` ile ses ve video dosyalarının izole `0700` dizinden `allow_agent_tools = true, plan_mode = true` ile okutulması.

---

## 6. Canlı Doğrulama Sonucu (2026-12-12, efeserver — host tarafından)

**Deney:** `ffmpeg` ile 8 sn, 640×360, 30 fps, H.264 + AAC test videosu (`testsrc2` arka plan, soldan sağa kayan mavi kutulu "MAVI KUTU 3" yazısı, 880 Hz sinüs ses) → çalışma dizinine `clip.mp4` (~900 KB).

```bash
cd <deney-dizini>
mini_harness --role designer --backend agy --allow-agent-tools --permission plan \
  --output-filter raw --cwd . \
  -p 'Open and watch the video file ./clip.mp4 (use your own file reading tool). Describe ... If you cannot actually perceive the video content, say so explicitly.'
```

**Sonuç (gemini-4-neon, native `read_file`):** ✅ Video **gerçek video olarak** işlendi:
- Yazıyı birebir okudu (`MAVI KUTU 3`), soldan sağa sabit hızla kaydığını ve ~5. saniyede sağ kenarda kırpılmaya başladığını tarif etti.
- `testsrc2` zaman kodunu (`00:00:07.467`, kare `224`) ve 30 fps'i doğru çıkardı; renk çubuklarını, hareketli şekilleri tarif etti.
- **Sesi duydu:** "sürekli, modülasyonsuz saf sinüs, ~660–880 Hz" (gerçek: 880 Hz).
- Süre: 8 sn (doğru).

**Çıkarımlar:**
1. agy için en sağlam video/ses yolu **dosyayı ajanın okuyabildiği dizine koyup yolunu prompt'ta vermek + `--allow-agent-tools`** (Telegram ses workaround'u ile aynı desen). Inline `resource`/`audio` bloğu gerekmez; 10 MiB inline sınırına da takılmaz.
2. Bu, `todo/fikir/roblox-stud-oyun-test-ortami.md` içindeki "ekran kaydı → neon" akışının ön koşulunu doğrular: `record_video` aracı yalnızca mp4'ü çalışma alanına (ör. `.mini_harness/recordings/`) yazıp yolu döndürmeli; model kendisi açar.
3. Önerilen genelleme (uygulanmadı): `uses_agy_file_audio_reader` → `uses_agy_file_media_reader` (audio + video + gif); Telegram'dan gelen video da inline yerine dosya yolu ile verilmeli.
4. Inline `resource` (`video/mp4`, ≤10 MiB) yolu hâlâ **doğrulanmadı**.
