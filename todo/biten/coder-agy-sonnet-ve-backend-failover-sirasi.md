> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Rol Aday Listeleri (`role_candidates`): `backend/model-seviye` Sıralı Seçim ve Kota Geçişi

- **Durum:** tamamlandı *(kod ve otomatik testler yeşil; ağ gerektiren canlı smoke kontrolü [`gercek-backend-canli-dogrulama.md`](../açık/gercek-backend-canli-dogrulama.md) içine taşındı)*
- **Tarih:** 2026-12-12 (2026-12-13: kullanıcının liste tasarımıyla genişletildi)

## Bağlam

Bugünkü seçim (`crates/harness-agent/src/tools/roles.rs`) üç ayrı adım:
1. **Backend sırası** koda gömülü (`role_candidate_backends`): varsayılan `agy` önce, sonra `claude → opencode → codex`; `subagent_default_backend = "auto"` ise fast için `agy → claude → opencode → codex`, diğerleri `claude → agy → opencode → codex`. Soğumadaki/kurulu olmayan backend atlanır.
2. **Model:** (rol, backend) başına **tek** model (`settings.rs` `default_role_model`; `subagent_roles` ile değiştirilebilir ama yine tek).
3. **Hesap:** backend seçildikten sonra router (`cache_robin`) o ailenin hesapları arasından seçer; rol karışmaz.

Sonuç: "agy hesaplarının Claude/GPT kotasıyla Sonnet" gibi aday tanımlanamıyor; agy'nin `agy/claude` kotası yalnız elle `--backend agy --model sonnet` ile kullanılıyor.

## İstenen (kullanıcı)

- 2026-12-12: `agy/sonnet` coder adayı olsun; kota bitince önce diğer agy/sonnet adayları, **en son `claude`**.
- 2026-12-13: Girdiler hesap adıyla değil **backend adıyla** yazılır: `claude/sonnet`, `agy/sonnet` (`efe/sonnet` değil).
- 2026-12-13: Her rol için **sıralı aday listesi**, ör. `["claude/sonnet-high", "agy/hydrogen-low", "codex/sol-high"]`; yeni aday eklemek tek satır olsun (ör. `"agy/sonnet-high"`). Aynı mekanizma **coder, designer, fast** (ve research) için.

## Tasarım Taslağı

```jsonc
// settings.json
"role_candidates": {
  "coder":    ["claude/sonnet-high", "agy/sonnet-high", "agy/hydrogen-xhigh", "codex/sol-high"],
  "designer": ["agy/neon-high", "claude/opus-high", "codex/astra-high"],
  "fast":     ["agy/hydrogen-low", "claude/haiku-medium", "codex/luna-medium"]
}
```

- **Girdi biçimi:** `<hedef>/<model>[-<seviye>]`
  - `<hedef>` = **backend/aile adı** — standart biçim (kullanıcı kararı 2026-12-13): `claude/sonnet`, `agy/sonnet`, `codex/sol`, `opencode/...` (`chatgpt` = `codex` takma adı). Ailedeki uygun hesabı router kotaya göre seçer → hesaplar arası dağıtım korunur. Hesap adı (`efe/sonnet`) standart biçim **değil**; belirli hesaba sabitleme gerekirse ayrı, açık bir sözdizimiyle (ör. `claude@efe/sonnet-high`) ileride eklenebilir — tasarımda karar.
  - `<model>` kısa ad (`sonnet`, `sol`, `luna`, `hydrogen`) → o backend'in **canlı model kataloğunda** eşleştirilir (`role_catalog`); tam kimlik de yazılabilir (`gpt-6.2-sol`, `gemini-4-hydrogen`). Katalogda yoksa aday **atlanır** (hata değil, not düşülür).
  - `<seviye>` yoksa rolün varsayılan reasoning'i. Model adlarındaki `-` ile karışmaması için ayrıştırma: son `-` sonrası bilinen seviye kümesindeyse (`low|medium|high|xhigh|max|ultra|persistent|minimal`) seviye sayılır.
- **Seçim algoritması:** liste sırayla taranır; aday atlanır eğer: hesap kapalı / girişi düşmüş / soğumada, ya da **o modelin kota grubu** bitmiş (agy'de Sonnet için `Claude/GPT` grubu, Hydrogen için `Gemini` grubu — `chosen_window_buckets` model ipucuyla zaten grup seçiyor). İlk uygun aday kazanır.
- **Çalışma sırasında kota hatası** (agy `⚠ Individual quota reached`, çıkış 75 — `bug/006`; Claude/Codex limit hataları): o aday soğumaya alınır, **listedeki bir sonraki adaya** geçilir (aynı ailenin diğer hesapları `aile/…` girdisinde router tarafından zaten denenir).
- **Geriye uyum:** `role_candidates` tanımlı değilse bugünkü sistem aynen çalışır; eski `subagent_roles` tek-model biçimi okunmaya devam eder. Açık `--backend` / `--model` / `--account` verilirse liste devre dışı.
- **Görünürlük:** `mini_harness account usage -v` ve `-h agent`: her rolün listesi, her adayın durumu (uygun / kota bitti / kapalı / katalogda yok) ve seçilen aday.
- **Komutlar:** `/role coder list`, `/role coder add <girdi> [--at N]`, `/role coder remove <N|girdi>`, `/role coder move <N> <M>`; Telegram/Web/Neovim ayar ekranları sonra.
- **Güvenlik:** liste yalnız insan tarafından düzenlenir (`settings.json`, CLI, Admin + step-up); LLM/subagent değiştiremez. Hesap sabitlemesi mevcut `account` pin kurallarını (aile uyumu, kapalı hesap reddi) kullanır.

## Yapılacaklar / Doğrulama

- [x] `settings.json` `role_candidates` + ayrıştırıcı (`RoleCandidate { backend, account, model, reasoning }`) + testler (`2b980a7`).
- [x] `resolve_role_with_candidates` / `resolve_role_with_loaded_candidates`: liste varsa adayları sırayla değerlendir (aile sağlığı + model kota grubu + hesap durumu); seçimde `account` pin'i ve `account_policy` ile uyum (`2b980a7`).
- [x] Canlı katalog eşleştirme (`role_catalog::select_role_model_from_catalog`) + `agy` Sonnet/Gemini grup ayrımı (`agy_quota_group_for_model`).
- [x] In-band kota hatasında sonraki adaya/hesaba geçiş (yerel `-p`, uzak `connect -p`, subagent `exec.rs`, `oneshot.rs`).
- [x] Görünürlük (`account usage -v` grup bazlı ağırlıklar + rol aday tablosu, `-h agent`) ve `mini_harness role` / `/role` komutları (subagent içi mutasyon reddi).
- [x] Testler: sıralı tarama, backend girdileri + `@account` sabitleme, kota grubu bitince atlama (agy Gemini bitmiş ama Claude/GPT dolu → `agy/sonnet`), katalog eşleştirme, geriye uyum, açık `--backend/--model` önceliği, `account usage` grup tablosu.
- [x] Dokümanlar: `crates/harness-agent/architecture.md`, `mini_harness -h agent`.
- [x] Canlı doğrulama: otomatik mock/entegrasyon testleri yeşil (`open_or_resume_session`, `run_oneshot_with_quota_failover`, `execute_fleet_task`, `decide_handoff_retry`); ağ gerektiren gerçek `agy` smoke kontrolü [`todo/açık/gercek-backend-canli-dogrulama.md`](../açık/gercek-backend-canli-dogrulama.md) listesine taşındı.
