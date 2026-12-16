# 009 — Rol router'ı 5 saatlik kotası bitmiş/az kalmış hesabı seçiyor

- **Tarih:** 2026-12-16
- **Bileşen:** `crates/harness-agent/src/tools/roles.rs` (rol aday sıralaması, ~1283 `ranked ... ahead of` logu), `crates/harness-agent/src/accounts/{weight,router,usage}.rs` (`quota_factor`, `QUOTA_FACTOR_FLOOR`, `exhausted_accounts`, `low_quota_pct`)

## Gözlem

Aynı gün iki kez düz `mini_harness --role coder|designer` çağrısı, 5 saatlik kotası tükenmiş hesaba düştü:

```
[role] ranked `agy/sonnet-high` (primary p100, agy/claude/gpt, score 0.67) ahead of `agy/gemini-4-hydrogen-xhigh` (..., score 0.28)
⚠ 5-hour third-party usage limit reached. ... Resets in 3h27m
[quota] agy/sonnet hit quota; retrying on agy/gemini-4-hydrogen...
⚠ Individual quota reached. ... Resets in 3h0m
Error: account `mustafa-gemini` hit its quota ... exit=75
```

O anda `account usage`: `mustafa-gemini` agy/claude 5h **%0**, agy/gemini 5h **%0** (haftalık %75 duruyordu); `murat-agy` 5h %100, `efe-gemini` agy/claude 5h %97. Yani kotası olan hesaplar varken tükenmiş hesap seçildi ve failover da aynı tükenmiş hesapta başka model ailesine geçip işi bitirdi (kalan iş yarım kaldı, paralel başlatılan ikinci iş hiç çalışmadı).

## Kullanıcı notu

- Sorun büyük ihtimalle 5h kotanın **dolu ya da az kalmış** olması: agy/claude (Claude/GPT) 5h kotası Gemini'ye göre çok daha düşük, kısa sürede bitebiliyor.
- Fikir: işin büyüklüğüne göre hangi kotanın kullanılacağı bir judge ile seçilebilir (bkz. `todo/fikir/luna-judge-katmani.md` madde 5 "görev büyüklüğü → rol seçimi"; o fikir ONAYSIZ BAŞLAMA, bu bug'ın düzeltmesi onu gerektirmez).

## Kök neden (kullanıcı, 2026-12-16)

agy/claude (Claude/GPT) kota grubunun **5 saatlik kotası mutlak olarak küçük**. Pencere sıfırlanınca `%100 left` görünüyor ve ağırlık formülü (`quota_factor = min(q5h, q7d)/100`) onu Gemini grubuyla ya da Claude/ChatGPT hesaplarıyla eşit güçte sayıyor; rol skoru (model önceliği) da onu öne çıkarıyor. Birkaç büyük iş (designer yönetici + subagent'lar) bu küçük kotayı dakikalar içinde bitiriyor. Yani yüzde olarak dolu ama kapasite olarak küçük.

## Muhtemel ek nedenler (doğrulanacak)

1. `QUOTA_FACTOR_FLOOR` %0 kotalı hesaba da sıfırdan büyük ağırlık veriyor; rol skoru (backend/model önceliği) bunu bastırıyor.
2. Kota önbelleği bayat (`cached_quota_windows_for_model`) ya da agy model grubu (`agy_quota_group_for_model`) Claude/GPT ile Gemini pencerelerini karıştırıyor.
3. Failover, `hit quota` sonrası aynı hesabı `exhausted` işaretlemeden başka modelle yeniden deniyor.

## Kabul kriterleri

- Kota ağırlığı yüzdeyle birlikte **grup kapasitesini** hesaba katar: her kota grubuna (örn. agy `claude/gpt`, agy `gemini`, `claude`, `chatgpt`) aile/katalog tanımında göreli bir kapasite katsayısı verilir (agy/claude küçük); `%100` küçük grup, `%100` büyük gruptan daha düşük ağırlık alır. Katsayı veri tablosunda durur (S11 `AccountFamilySpec` / `QuotaGroupSpec`), kodda dağınık sabit olmaz.

- Seçilen modelin kota grubunda 5h (veya 7d) kalan %0 olan hesap, sağlıklı aday varken asla seçilmez; `low_quota_pct` altı olanlar sağlıklı adaylardan sonra gelir.
- `hit quota` sonrası failover önce **başka hesaba** geçer; aynı hesabın tükenmiş grubu o oturum boyunca `exhausted` sayılır.
- `[role] ranked ...` logu seçilen hesabın 5h/7d kalanını gösterir.
- Birim testi: biri %0, biri %100 5h kotalı iki hesap → %100 olan seçilir; agy Claude/GPT ve Gemini pencereleri ayrı değerlendirilir.
