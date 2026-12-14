# Roblox Oyun Geliştirme Deneme Ortamı (Stud + Monitörsüz GPU Masaüstü + Video) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-12

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca deneme ortamı fikri olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden oyun projesi, konteyner imajı veya `desktop` aracı için tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.** Araştırma notları: `docs/research/` (harness kısıtları, agy dosya/medya girdisi).

## Bağlam

Kullanıcı ileride uzaktan (Telegram üzerinden) bir Roblox oyunu geliştirtmek ve ajanların oyunu **gerçek video** izleyerek test etmesini istiyor. `efeserver`'da monitör yok; GPU: AMD Radeon 680M (`/dev/dri/renderD128`).

- **Kod tarafı (Linux'ta tamamen mümkün):** Rojo (dosya ↔ Roblox modeli), Rokit, Wally, StyLua, Selene; `rojo build -o game.rbxl`; Lune ile headless Luau testleri; Open Cloud Place Publishing API ile yayın (API anahtarı sır — ajanlara verilmez, sunucuda betik yayınlar).
- **Studio / oyun istemcisi:** [Stud](https://github.com/CatPieLeaf/Stud) (AGPL-3.0, Flathub `io.github.catpieleaf.Stud`) Roblox'un **gerçek macOS istemcisini ve Roblox Studio'yu** değiştirmeden [Rosemary](https://github.com/microlift/rosemary) ile Linux'ta çalıştırır (Metal→Vulkan, SDL3, Wayland/X11). Alternatifler: Vinegar (Wine), Sober (yalnız oyuncu), TuxBlox, rustudio.
- **Monitörsüz çalışma fikri:** rootless podman konteyneri + `/dev/dri` + GPU destekli headless compositor (`gamescope --backend headless` veya `sway` headless; Xvfb Vulkan sunumu için uygun değil) + PipeWire + `wf-recorder`/`ffmpeg` ile 30–60 fps sesli **video** kaydı + `wtype`/`ydotool` girdi + insan girişi için `wayvnc` → yerel VNC istemcisiyle bağlantı (uzak worker için `fleet forward` üzerinden).
- **Video → model:** neon / hydrogen tam video işleyebilir; 1–2 fps kare dizisi (mevcut `browser record_clip`) yetersiz. Kayıt mp4 olarak agy'ye verilir (yöntem araştırması: `docs/research/`).

## Yapılacaklar / Tasarım Notları (Yalnızca Onay Sonrası)

- [ ] Deneme: konteynerde Stud AppImage (extract) + headless compositor + `/dev/dri` → Studio giriş ekranı açılıyor mu?
- [ ] 10 sn video kaydı → neon'a "videoda ne görüyorsun?" (agy video girdisi canlı doğrulama).
- [ ] `contrib/desktop` imajı + `desktop` MCP aracı (`screenshot`, `click`, `type`, `key`, `record_video`), `scope_request(kind="desktop")`, giriş oturumu ajanın göremediği ayrı volume'da, Roblox girişi yalnızca insan (uzak masaüstü).
- [ ] Rojo şablon projesi + Lune testleri + güvenli yayın betiği (API anahtarı ajan dışı).
- [ ] Roblox kuralları: ajanın Studio'da kendi oyununu test etmesi düşük risk; canlı sunucularda otomatik oynatma riskli — kaçınılacak.

## Tasarım Notu: Ajan Güdümlü Canlı Kontrol (2026-12-12)

Video her zaman en verimli yol değil; model ne zaman ne isteyeceğine **kendisi** karar vermeli. `desktop` aracı (ve ileride `browser`) bu yüzden **async kayıt + zaman damgalı olay** modeliyle tasarlanmalı:

- `record_start` → hemen `rec_id` döner; arka planda `wf-recorder`/`ffmpeg` 30–60 fps + ses.
- Kayıt sürerken `click` / `key` / `type` / `drag` / `scroll` anında döner ve kayıt başlangıcına göre **zaman damgası** alır.
- `screenshot` her an (kayıt sürerken de); bileşik kullanım: `click {x,y, then:"screenshot", delay_ms:300}`.
- `record_stop` → mp4 yolu + **olay günlüğü** (`t=1.23s click(410,220)`, `t=2.05s key Enter`); model videoyu izlerken tepkiyi girdiye eşler.
- `logs_tail` (Studio Output/log, uygulama stdout — Roblox `print` çıktısı), `wait_for {log_regex | screen_region_changed, timeout}`.
- Bugünkü kısıt (`browser`): eylemler seri, `record_clip` bloklayıcı + ≤2 fps/10 sn, sessiz; uygulama IO olayı yakalanmıyor.
- Model gerçek zamanlı akış izlemez: döngü "kısa kayıt → izle → karar" (tur başına birkaç sn); UI/menü/mantık testleri uygun, refleks gerektiren oynanış zor.
- Araç host tarafında (sandbox dışı) çalışır; ajan sandbox'ı gevşetilmez, podman/`/dev/dri` yalnızca aracın elinde.

## Tasarım Notu: Senaryo Betiği (`run_script`) — Eşzamanlı Olay Zaman Çizelgesi (2026-12-12)

Tek tek araç çağrısı tur başına saniyeler sürer; zamanlama hassas testler için model **senaryo betiği** yazar, araç bunu konteyner içinde çalıştırır:

```python
start_video(30)          # non-blocking
sleep(1)
send_key("k")            # anlık
send_key("A", hold=1)    # 1 sn basılı
click(320, 1040)
screenshot("click1")
wait_for_log(r"Spawned", timeout=20)
```

- `desktop` eylemi: `run_script {code, timeout}`; betik **host'ta değil oyun konteynerinde** çalışır (ağ kapalı, giriş-oturumu volume'u betiğe görünmez).
- Konteynerdeki `mh_desktop` kütüphanesi: `start_video/stop_video`, `screenshot`, `send_key(key, hold=)`, `type_text`, `click`, `drag`, `scroll`, `move`, `sleep`, `wait_for_log`, `wait_for_change(region)`, `read_log` (altında `ydotool`/`xdotool` + `ffmpeg`).
- Her çağrı otomatik olarak `events.jsonl`'e kayıt başlangıcına göre zaman damgasıyla yazılır.
- Dönüş: `recordings/<run>/{video.mp4, *.png, events.jsonl, stdout.txt}` yolları → model native `read_file` ile okur (canlı doğrulandı).
- Model iki modu karıştırır: keşif = tekil araç çağrıları; bilinen senaryo / regresyon = betik (projeye kaydedilebilir, tekrar çalıştırılabilir). Refleks gerektiren tepkiyi betik verir (koşul/döngü).
- Ara adım: `browser` aracına aynı API'li Playwright betik modu (web için daha küçük ilk deneme).
