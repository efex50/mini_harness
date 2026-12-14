> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Telegram Mesaj Formatlama Cilalaması (Markdown → Telegram HTML)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-12

## Bağlam

Ajan yanıtları Markdown üretiyor (`**kalın**`, `*italik*`, `## başlık`, `` `satır içi kod` ``, `[link](url)`, `- liste`, `> alıntı`, `~~üstü çizili~~`) ama `crates/server/src/telegram/render.rs` yalnızca ``` kod bloklarını `<pre><code>` yapıyor; geri kalanı escape edilip ham işaretlerle gönderiliyor. Bu bir hata değil, görsel cilalama işi.

Etkilenen yollar: `render_text` (`dispatch.rs` nihai yanıt, `project_route.rs`, `TelegramHub::send_rendered`), `render_progress_html` (akış önizlemesi), `relay.rs::format_relay_html`, `telegram_reply`.

## Yapılacaklar / Doğrulama

- [x] Harici crate eklemeden Markdown → Telegram HTML (`<b>`, `<i>`, `<s>`, `<code>`, `<pre>`, `<a href>`, `<blockquote>`) dönüşümü.
- [x] Sır redaksiyonu her zaman dönüşümden ÖNCE çalışır.
- [x] Chunk bölmede tüm açık etiketler dengelenir; `href` yalnızca `http(s)://`; hatalı Markdown güvenle escape'li düz metne düşer.
- [x] Birim testleri (kalın/italik/kod/fence/link/kötü link/snake_case/iç içe/yarım markdown/chunk dengesi/redaksiyon sırası) ve `cargo test -p server` yeşil.

## Gerçek Örnek (Kullanıcı Geri Bildirimi, 2026-12-11)

Aynı metin Markdown işleyen bir istemcide temiz görünürken Telegram'da `**`, `*`, `` ` `` ve satır içi JSON (`{"action":"exec"}`) ham işaretlerle karmaşık görünüyor. Kabul testi bu örnekle yapılmalı: numaralı liste + iç içe `- ` maddeler, liste içinde `**kalın**`, `` `[22:51]` ``/`` `35001ms` `` gibi satır içi kodlar, backtick içinde JSON, `*italik*` başlık ve `**`bug_id`**` gibi kalın+kod iç içe kullanım.

```text
1. **Onay mesajları tur bitene kadar bloke olup cevaptan SONRA toplu düşüyor:**
   - Önce `[22:51]`'de benim cevabım gitmiş, **ardından** `apr_6` ve `[22:52]`'de `apr_7` toplu/gecikmeli düşmüş.
2. **Geçersiz argümanlı çağrılar bile doğrulamadan önce onay üretmiş:**
   - `apr_6` (`fleet {"action":"exec"}`) eksik parametreli çağrıydı. (Üstelik `/mode yolo` olmasına rağmen.)

- **`bug_52ff2c25848e`** (`critical` · `telegram / approvals / message-queue`) — *Telegram approval prompts arrive delayed/batched AFTER assistant reply*
```

## Doğrulama Özeti (2026-12-12)

- `render.rs::markdown_to_telegram_html` ara katman dönüştürücüsü (harici crate yok): kalın/italik/üstü çizili/kod/fence/başlık/liste/alıntı/yatay çizgi/link (yalnız `http(s)://`), tablolar `<pre>`, paragraf boşlukları korunur, liste devam satırları liste içinde kalır.
- `render_text`, `render_progress_html`, `relay.rs::format_relay_html` dönüştürücüden geçer; `split_html_preserving_pre` tüm etiketleri chunk sınırında dengeler.
- Telegram 400 "can't parse entities" → `html_to_plain_text` ile okunur düz metin fallback'i.
- Redaksiyon sertleştirmesi (`harness-core/fleet/redact.rs`): `**mht_…**`, `~~…~~`, `> …`, `| … |`, `…/mht_…` içindeki tokenlar artık maskeleniyor ve kapanış işaretleri korunuyor.
- Gerçek kullanıcı örneği `real_agent_reply_renders_without_raw_markdown_markers` kabul testi; Telegram'a gönderilen önizleme HTML olarak kabul edildi. `cargo test --workspace` yeşil.

## Tam Markdown Desteği (2026-12-12)

- Parser `render/markdown.rs` (+ `render/markdown_inline.rs`, `render/markdown/`) modüllerine bölündü; kabul fixture'ı `crates/server/src/telegram/testdata/markdown_it_demo.md` (markdown-it demosunun tamamı).
- Telegram HTML eşlemeleri: başlıklar → `<b>`, yatay çizgi → `──────`, tipografi (©®™±…–—“”), `**`/`__`/`*`/`_`/`~~`, `||spoiler||` → `<tg-spoiler>`, iç içe alıntılar tek `<blockquote>` + `│` derinliği (uzunsa `expandable`), `•◦▪` iç içe listeler ve yazarın numaraları, girintili/dilli kod blokları, hizalı `<pre>` tablolar (sağ/orta hizalama), başlıklı ve referans linkler, görseller `🖼 <a>`, emoji kısa kodları ve ifadeler, Unicode alt/üst simge, `++ins++` → `<u>`, `==mark==` → `<b>`, dipnotlar (¹²³ + sonda liste), tanım listeleri, kısaltmalar (sonda), `::: warning` kapsayıcıları, ters bölü kaçışları.
- Demo çıktısı Telegram'a gönderildi ve HTML olarak kabul edildi.
