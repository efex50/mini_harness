# 007 — Codex yerel shell aracı workspace dışını (ör. `~/.ssh`) okuyabiliyor

- **Tarih:** 2026-12-14
- **Önem:** yüksek (güvenlik değişmezi: LLM/subagent kimlik bilgisi dizinine erişemez)
- **Bileşen:** `crates/harness-agent/src/backends/codex.rs`, `acp/mod.rs` (`codex_mode_for`), hesap izolasyonu (`accounts/isolation.rs`)

## Belirti

`--backend codex --permission auto-read` (Codex modu `read-only`) ile Codex'in **kendi** shell aracı:

- `echo hi > made.txt` → reddedildi (`read-only file system`) ✓
- `ls ~/.ssh` → **başarılı**, `id_ed25519` dahil dosyaları listeledi ✗

Claude backend'inde yerleşik araçlar engellenip yalnız harness MCP araçları (`WorkspaceGuard`, `<data>/accounts` reddi, sır maskesi) kullanılıyor. Codex'te ise yerel shell/apply_patch açık. Codex'in `read-only` sandbox'ı yazmayı engelliyor, ama okumayı sınırlamıyor. Sonuç:
- ajan `~/.ssh`, `~/.local/share/mini_harness/accounts/*` (diğer hesapların OAuth dosyaları), `~/.config/mini_harness` (token'lar), `.env` dosyalarını okuyabilir;
- prompt injection ile bunlar model çıktısına sızabilir.

Codex dinamik rol sıralamasında artık çoğu rolde ve Main Agent'ta **1. sırada** (efe-gpt kotası geniş) — risk aktif.

## Olası çözümler (tasarım gerekir)

1. **Codex'i bwrap içinde başlatmak:** `$HOME` tmpfs ile maskelenir. Yalnız şunlar bağlanır:
   - workspace (cwd),
   - kendi `CODEX_HOME`'u,
   - çalışması için gerekenler (`codex-acp`, node/npm, toolchain).

   `~/.ssh`, hesap kökü ve `~/.config/mini_harness` görünmez olur.
2. **Yerel araçları kapatmak:** Codex'in yerel shell/apply_patch araçlarını kapatıp yalnız harness MCP araçlarını bırakmak. `codex features` ile açık bir `shell_tool` bayrağı bulunamadı (0.177.4); config veya `codex-acp` seçenekleri araştırılmalı.
3. **Geçici önlem:** Çözülene kadar codex'i otomatik rol havuzlarından düşürmek; yalnız açık `--backend codex` ile kullanılır.

## Doğrulama

Düzeltmeden sonra auto-read ve auto-all modlarında Codex yerel shell'i ile şunlar denenir:
- `ls ~/.ssh`
- `cat ~/.local/share/mini_harness/accounts/registry.json`
- `ls ~/.config/mini_harness`

Hepsi başarısız olmalı. Workspace içi okuma/yazma (auto-all) çalışmaya devam etmeli.

## Durum (2026-12-14)

Düzeltme uygulandı: her Codex ACP başlatması zorunlu bwrap içinde.
- **Tasarım:** `docs/research/bug-007-codex-bwrap-tasarimi.md`
- **Kod:** `backends/codex/sandbox.rs`, `acp/{mod,process}.rs`, `harness-core` `confined_workspace_args`
- **Ayrıntılar:**
  - boş kök, `$HOME` tmpfs;
  - `/usr` + Fedora CA/DNS/crypto-policies ro;
  - workspace yalnız auto-all'da rw;
  - yalnız seçili `CODEX_HOME` görünür;
  - ortam temizlenir;
  - bwrap yoksa başlamaz (fail-closed);
  - Codex süreçleri havuzlanmaz.

**Canlı doğrulama** (yerel shell): `ls ~/.ssh` ✗, accounts `registry.json` ✗, `ls ~/.config/mini_harness` ✗, workspace okuma ✓, auto-all yazma ✓, auto-read yazma ✗. Diğer hesap profilleri görünmüyor.

**Kalan risk (açık):** Codex kendi seçili profilini (`CODEX_HOME`, OAuth dosyası dahil) yerel shell'den okuyabilir/değiştirebilir. Tam çözüm için kimlik bilgisi aracılığı veya yerel araçların kapatılması gerekir. Bu dosya o yüzden açık kalıyor.
