> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Neovim UI: Toolcall İç İçe (Nested) Fold & Araç Adı Etiketleri

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

`chat.lua` içinde 3+ ardışık tool çağrısı tek seviyeli `tool_group` fold'unda birleştirildiği için grubu açınca tüm tool çıktıları birden açılıyordu; tekil kapalı tool kutularında araç adı yazmıyor, grup özetinde de `MCP Tool <tool>` / `Run mcp_mini-harness_<tool>` başlıkları `MCP×49` gibi bozuk çıkıyordu.

## Yapılacaklar / Doğrulama

- [x] **2 Seviyeli İç İçe Fold (`crates/client/nvim/chat.lua`):** `M.fold_ranges` `tool_group` içine `children` alt aralıkları ekledi; `M.foldexpr` her alt tool için `>2`/`2`, `M.foldtext` `vim.v.foldlevel` değerine göre seviye 1'de grup özeti / seviye 2'de tekil tool kutusu döndürüyor; `foldminlines = 0` ile 1 satırlık tool'lar da katlanıyor. `<CR>`/`<2-LeftMouse>` tek seviye (`zo`/`zc`) açıp kapatıyor, `<S-CR>` (`zC`) grubu tek tuşla tekrar kapatıyor.
- [x] **Araç Adı Normalizasyonu & Etiketleme (`chat.lua`):** `MCP Tool `, `Run mcp_mini-harness_`, `mcp__mini-harness__`, `mini-harness/` ve `mcp(mini-harness/...)` önekleri ayıklanarak hem tekil kapalı kutuda (`▸ tool · edit (N lines)`) hem grup özetinde (`▸ 49 tool calls (read×20, edit×12, ls×7)`) kanonik araç adları gösteriliyor.
- [x] **`ToolUpdate.title` İletimi (`repl-core` + `nvim_bridge` + `init.lua` + `chat.lua`):** `SessionEvent::ToolTitle` → `TranscriptOp::UpdateTitle` → `op: "title"` → `chat.set_title` hattı kuruldu.
- [x] **Doğrulama:** Headless Neovim Lua testleri (`94 tests, 0 failed`), `cargo test -p repl-core -p client` (`34 + 151` yeşil) geçti.
