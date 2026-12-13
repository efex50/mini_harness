# Rol Aday Listeleri (`role_candidates`): `backend/model-seviye` Sıralı Seçim ve Kota Geçişi

- **Durum:** açık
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
- 2026-12-13: Liste **Main Agent'ın JSON dosyasında** dursun (yerel `settings.json`'da değil): `<data>/server/main_agent/role_candidates.json`.
- 2026-12-13: Her rol için **sıralı aday listesi**, ör. `["claude/sonnet-high", "agy/hydrogen-low", "codex/sol-high"]`; yeni aday eklemek tek satır olsun (ör. `"agy/sonnet-high"`). Aynı mekanizma **coder, designer, fast** (ve research) için.

## Tasarım Taslağı

```jsonc
// <data>/server/main_agent/role_candidates.json  (ör. ~/.config/mini_harness/server/main_agent/)
{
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
- **Konum:** tek doğruluk kaynağı Main Agent dizinindeki `role_candidates.json` (0600, atomik yazım, bozuk/eksikse uyarı + bugünkü varsayılanlar). Sunucu (Main Agent, Middle Manager, uzak `connect --role`) ve yerel CLI (`mini_harness --role`, aynı makinede veri dizini varsa) bu dosyayı okur. Main Agent LLM'i/subagent'lar dosyayı **değiştiremez** (`WorkspaceGuard` reddi; düzenleme yalnız insan: CLI `/role`, Telegram Admin + step-up, Web Admin + step-up).
- **Geriye uyum:** `role_candidates` tanımlı değilse bugünkü sistem aynen çalışır; eski `subagent_roles` tek-model biçimi okunmaya devam eder. Açık `--backend` / `--model` / `--account` verilirse liste devre dışı.
- **Görünürlük:** `mini_harness account usage -v` ve `-h agent`: her rolün listesi, her adayın durumu (uygun / kota bitti / kapalı / katalogda yok) ve seçilen aday.
- **Komutlar:** `/role coder list`, `/role coder add <girdi> [--at N]`, `/role coder remove <N|girdi>`, `/role coder move <N> <M>`; Telegram/Web/Neovim ayar ekranları sonra.
- **Güvenlik:** liste yalnız insan tarafından düzenlenir (`settings.json`, CLI, Admin + step-up); LLM/subagent değiştiremez. Hesap sabitlemesi mevcut `account` pin kurallarını (aile uyumu, kapalı hesap reddi) kullanır.

## Yapılacaklar / Doğrulama

- [ ] Tasarım danışmanlığı: Astra (`--backend codex`, advisor) — ayrıştırma kuralları, hesap/aile çakışması, router ile etkileşim, soğuma/geçiş, uzak `connect --role` yolu.
- [ ] `settings.json` `role_candidates` + ayrıştırıcı (`RoleCandidate { backend: Family, account_pin: Option<String>, model: String, reasoning: Option<String> }`) + testler.
- [ ] `resolve_role_with`: liste varsa adayları sırayla değerlendir (aile sağlığı + model kota grubu + hesap durumu); seçimde `account` pin'i ve `account_policy` ile uyum.
- [ ] Canlı katalog eşleştirme (`role_catalog::select_role_model_from_catalog`); `agy` üzerinde Sonnet kimliğini doğrula.
- [ ] In-band kota hatasında sonraki adaya geçiş (yerel ACP, subagent, uzak `connect --role` sunucu tarafı — `todo/biten/remote-connect-role-ve-hesap-yonlendirme.md`).
- [ ] Görünürlük (`account usage -v`, `-h agent`) ve `/role` komutları.
- [ ] Testler: sıralı tarama, backend girdileri (+ varsa açık hesap sabitleme sözdizimi), kota grubu bitince atlama (agy Gemini bitmiş ama Claude/GPT dolu → `agy/sonnet` seçilir), çalışma sırasında geçiş, katalogda olmayan aday, geriye uyum, açık `--backend/--model` önceliği.
- [ ] Dokümanlar: `crates/harness-agent/architecture.md`, `mini_harness -h agent`.
