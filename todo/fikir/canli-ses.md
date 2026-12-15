# Canlı Ses / Mikrofon Desteği (agy + MCP köprüsü, Discord ses odası) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-16

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam

Harness'a canlı mikrofonla konuşabilmek (yerel/uzak mikrofon, ileride Discord ses odası). Bugün yalnızca Telegram sesli mesajları var (`crates/server/src/telegram/media.rs`, agy `read_file` üzerinden; agy ACP `promptCapabilities.audio = false`).

- `agy mic-serve [--addr 127.0.0.1:4713]`: bu makinenin mikrofonunu başka hosttaki agy CLI'a sunar (loopback + SSH tüneli). Protokol belgesiz → doğrudan tersine mühendislikle API'ye çevirmek kırılgan/ToS riskli; **yapılmayacak**.

## Seçenek A — İzole agy + tmux + MCP köprüsü (önerilen ilk deney)

```
mikrofon ──(agy mic-serve | PipeWire soketi)──▶ bwrap[ tmux[ agy etkileşimli + ses ] ]
                                                   │ MCP: harness_say(text)
                                                   ▼
                                         mini_harness → Main Agent
```

- **İzolasyon:** mevcut agy bwrap hesap-profili bağlaması + yalnız mikrofon erişimi (`$XDG_RUNTIME_DIR/pipewire-0` ro-bind) ya da hiç soket açmadan `agy mic-serve` + SSH tüneli.
- **MCP:** `agy mcp add` ile dar bir harness MCP'si; tek araç `harness_say(text)`. Metin `<data source="voice">` içinde, en düşük yetkiyle iletilir; token argv'de değil env/soket ile; çıktı `redact_secrets`'ten geçer.
- **tmux:** oturumu ayakta tutma, `send-keys` ile mic aç/kapa, `capture-pane` ile durum.
- **Dezavantajlar:** her cümle bir agy LLM turu (kota + gecikme, modelin metni özetleme/değiştirme riski); TUI kazıma kırılgan; agy'nin TTS'i olup olmadığı bilinmiyor; Discord/Telegram'ı çözmez (sanal PipeWire mic ile dolambaçlı mümkün).

## Seçenek B — Kendi ses hattımız (uzun vadeli)

`ses kaynağı → ses köprüsü (server) → STT (yerel whisper.cpp | Gemini Live API key) → Main Agent → (ops.) TTS (piper) → geri`

| Kaynak | Zorluk | Not |
|---|---|---|
| Neovim / yerel bas-konuş | kolay | `pw-record` veya Rust `cpal` → sunucuya akış |
| Discord ses odası | orta | Bot ses kanalına katılır, `songbird` ile alım; DAVE E2EE alımı zorlaştırabilir, önce PoC |
| Telegram araması | zor/riskli | Bot API arama desteklemez; userbot (MTProto) = hesap ban riski + yeni sır yükü. Sesli mesaj çoğu ihtiyaca yeter |

## Yapılacaklar (Yalnızca Onay Sonrası)

- [ ] **Spike (kodsuz):** agy'yi tmux içinde etkileşimli aç; ses özelliğinin transkripti nasıl ilettiğini ve yanıtı sesli okuyup okumadığını gözlemle.
- [ ] Spike olumluysa `harness_say` MCP aracının sözleşmesini tasarla (yetki seviyesi, kaynak etiketi, oran sınırı).
- [ ] Bwrap profili: mikrofon soketi bağlama veya `mic-serve` tüneli; fail-closed.
- [ ] Sonra: Seçenek B'de yerel bas-konuş → Discord dinleme botu → (gerekirse) TTS yanıtı.
