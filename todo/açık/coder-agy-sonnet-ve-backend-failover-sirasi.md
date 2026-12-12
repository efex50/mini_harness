# Coder Rolüne `agy/sonnet` Adayları ve Kota Bitince Backend Geçiş Sırası

- **Durum:** açık
- **Tarih:** 2026-12-12

## Bağlam

`coder` rolü bugün backend başına tek model eşliyor (`crates/harness-agent/src/tools/roles.rs`: `coder/agy = gemini-4-hydrogen (xhigh)`, `coder/claude = sonnet (high)`). `agy` üzerinden Claude Sonnet modeli de kullanılabildiği hâlde coder rolünde aday değil. Kota bittiğinde rol çözümü hesap/backend sağlığına göre bir backend seçiyor, ama "önce agy içinde kal, en son claude'a geç" gibi açık bir **öncelik sırası** yok.

İstenen (kullanıcı, 2026-12-12):
1. `agy/sonnet` (agy backend'i üzerinden Sonnet) **coder backend adayı** olarak eklensin.
2. Kota bittiğinde geçiş sırası: **önce diğer `agy`/`sonnet` adaylarına** (aynı backend'in diğer hesapları ve diğer agy modeli), **en son `claude` backend'ine** geçilsin.

## Yapılacaklar / Doğrulama

- [ ] Rol kataloğunda bir rol için **sıralı aday listesi** desteği: örn. `coder = [agy:gemini-4-hydrogen, agy:sonnet, claude:sonnet]` (`settings.json` `subagent_roles` ile özelleştirilebilir; eski tek-model biçimi geriye uyumlu okunmalı).
- [ ] `agy` üzerinde Sonnet model kimliğini canlı katalogdan doğrula (`role_catalog::select_role_model_from_catalog`); katalogda yoksa aday atlansın, hata vermesin.
- [ ] Geçiş sırası: aday listesinde sırayla ilerle; her aday için önce aynı backend'in sağlıklı diğer hesapları (`cache_robin` ağırlıklı seçim) denenir, aile tamamen soğumadaysa/kotası bittiyse bir sonraki adaya geçilir; `claude` backend'i en son.
- [ ] Bu sıra hem başlangıç seçiminde (`resolve_role_with` + `accounts::family_health`) hem de in-band kota hatasında (agy `⚠ Individual quota reached`, çıkış kodu 75; bkz. `bug/006`) uygulansın.
- [ ] Uzak `connect --role coder` (bkz. `todo/biten/remote-connect-role-ve-hesap-yonlendirme.md`) sunucu tarafında aynı sırayı kullansın.
- [ ] `mini_harness account usage` / `-h agent` çıktısında rolün aday sırası ve hangisinin seçildiği görünsün.
- [ ] Testler: aday sırası, agy ailesi soğumadayken agy/sonnet → claude geçişi, eski `subagent_roles` biçimiyle geriye uyumluluk.
