# OpenCode Tarzı TUI Yeniden Tasarım Planı (`mini_harness`)

## Goal Description

`mini_harness`'ın mevcut tam ekran TUI'si ([src/ui.rs](file:///home/efe/projeler/mini_harness/src/ui.rs), ~4515 satır) tek bir dosya içinde klasik `Borders::ALL` kutu düzeniyle (3 satırlık durum çubuğu, tam çerçeveli transcript, 3 satırlık tek satır input) çalışıyor.

Bu plan, **OpenCode TUI**'nin modern terminal deneyimini (koyu düşük kontrastlı yüzeyler, ağır kutu çizgileri yerine arka plan blokları ve sol dikey accent bar'lar, sağda açılır/kapanır context + fleet sidebar'ı, çok satırlı composer + model/reasoning/mode rozetleri, katlanabilir tool/diff kartları, `Ctrl+K` fuzzy komut paleti, markdown/kod renklendirme ve toast bildirimleri) **`ratatui 0.29`** üzerinde doğrudan Rust'ta yeniden inşa etmeyi ve aynı zamanda:
1. [src/ui.rs](file:///home/efe/projeler/mini_harness/src/ui.rs) monolitini bakımı kolay `src/ui/` alt modüllerine bölmeyi,
2. [TODO.md](file:///home/efe/projeler/mini_harness/TODO.md)'deki **`/model` ve `/reason` birleştirme/kaldırma (`Ctrl+P` standardı)** ve **F23 (`Ctrl+K` komut paleti)** maddelerini bu mimariye doğal biçimde entegre etmeyi,
3. Slim `worker` binary'sinin (`--no-default-features --features worker`) **0 bayt** ek bağımlılık almasını garanti etmeyi amaçlar.

---

## Approved Decisions

> [!IMPORTANT]
> Kullanıcı tarafından onaylanan tasarım kararları (2026-11-28):
> 1. **Syntax highlighting & Markdown:** Kütüphane kullanılacak — `pulldown-cmark` + `syntect` (`tui` feature'ı altında `optional = true`; slim `worker` binary'sine **0 bayt** sızıntı).
> 2. **Fuzzy arama (`Ctrl+K` / `Ctrl+P`):** `nucleo-matcher = "0.3"` (`tui` feature'ı altında `optional = true`).
> 3. **Sağ Sidebar varsayılanı:** Geniş terminallerde (`width >= 110`) başlangıçta açık, `Ctrl+B` ile aç/kapa (`width < 96` iken otomatik gizlenir).
> 4. **`/model` ve `/reason` kaldırma:** `/model` ve `/reason` komutları kaldırılacak; model + reasoning seçimi tek standart akış olarak `Ctrl+P` (ve `Ctrl+K` komut paleti) üzerinden yapılacak.
> 5. **Renk derinliği:** Modern terminallerde 24-bit `Color::Rgb` (`Theme::opencode_dark()`), `NO_COLOR` / 16-renk terminallerde otomatik ANSI fallback (`Theme::ansi_fallback()`).

---

## Proposed Architecture

### Ekran Yerleşimi (OpenCode Tarzı)

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ mini_harness · session a1b2c3d4          [claude · opus · high]  [auto-read] │  <- 1 satır kenarlıksız header (bg_elevated)
├────────────────────────────────────────────────────┬─────────────────────────┤
│                                                    │ SESSION                 │
│ ▌ src/ui.rs dosyasını modüllere bölelim            │  backend   claude       │
│                                                    │  model     opus [high]  │
│   Tamam, önce mevcut bağımlılıkları inceleyelim.   │  mode      auto-read    │
│                                                    │  strict    BLOCKED      │
│   ▸ read  src/ui.rs (4515 lines)  12ms             │                         │
│   ▾ edit  Cargo.toml  +2 -0                        │ CONTEXT & CACHE         │
│     │ + nucleo-matcher = { version = "0.3", ... }  │  ctx       42k / 200k   │
│     │                                              │  cache     88% hit      │
│   [thought · 3 lines · Ctrl+T to expand]           │  cost      $0.14        │
│                                                    │                         │
│                                                    │ WORKERS (2 online)      │
│                                                    │  ● build-efeserver-7f3a │
│                                                    │  ● gpu-node-01 (busy)   │
│                                                    │                         │
│                                                    │ MODIFIED FILES (2)      │
│                                                    │  M src/ui/mod.rs        │
│                                                    │  M Cargo.toml           │
├────────────────────────────────────────────────────┴─────────────────────────┤
│ ▌ Prompt yazın... (Shift+Enter: yeni satır, / komutlar)                      │  <- 2-6 satır dinamik composer (sol accent bar)
│ ▌                                                                            │
│   claude/opus [high] · auto-read · Ctrl+P model · Ctrl+K palet · Ctrl+B yan  │  <- 1 satır alt bilgi çubuğu
└──────────────────────────────────────────────────────────────────────────────┘
```

### Modül Haritası

```mermaid
flowchart TD
    UI["src/ui/mod.rs (event loop + public run_tui)"]
    STATE["src/ui/state.rs (TuiApp, TranscriptEntry, Toast, SidebarState)"]
    THEME["src/ui/theme.rs (Theme, OpenCodeDark + AnsiFallback)"]
    LAYOUT["src/ui/layout.rs (responsive split, header, footer, toast overlay)"]
    TRANSCRIPT["src/ui/transcript.rs (blocks, collapsible tools/thoughts, scroll)"]
    MD["src/ui/markdown.rs (markdown + code highlight + diff coloring)"]
    COMPOSER["src/ui/composer.rs (multiline editor, grapheme cursor, slash popup)"]
    SIDEBAR["src/ui/sidebar.rs (session, usage/cache, workers, modified files)"]
    MODALS["src/ui/modals.rs (Ctrl+K CommandPalette, Ctrl+P ModelPicker, Permission)"]
    COMMANDS["src/ui/commands.rs (slash commands, history, settings, export/pager)"]

    UI --> STATE
    UI --> LAYOUT
    UI --> COMMANDS
    LAYOUT --> THEME
    LAYOUT --> TRANSCRIPT
    LAYOUT --> COMPOSER
    LAYOUT --> SIDEBAR
    LAYOUT --> MODALS
    TRANSCRIPT --> MD
    TRANSCRIPT --> THEME
    MODALS --> THEME
```

---

## Proposed Changes

Uygulama 6 bağımsız, sırayla teslim edilebilir faza (TODO maddeleri **T1–T6**) bölünür:

### Faz T1 — `src/ui.rs` Modül Bölme & Tema Sistemi (Davranış Koruyucu Refaktör)

#### [DELETE] [ui.rs](file:///home/efe/projeler/mini_harness/src/ui.rs)
#### [NEW] `src/ui/mod.rs`, `src/ui/state.rs`, `src/ui/theme.rs`, `src/ui/commands.rs`, `src/ui/modals.rs`
- 4515 satırlık `src/ui.rs`'i davranış değiştirmeden temiz alt modüllere ayır.
- `Theme` struct'ını tanımla (`bg_base`, `bg_surface`, `bg_elevated`, `bg_user`, `fg_primary`, `fg_muted`, `accent`, `accent_alt`, `success`, `warning`, `danger`, `diff_add_bg`, `diff_del_bg`) ve iki yerleşik profil sun:
  - `Theme::opencode_dark()` (24-bit truecolor)
  - `Theme::ansi_fallback()` (`NO_COLOR` veya truecolor desteklemeyen terminaller için otomatik tespit)
- Mevcut tüm `ui::tests` testleri ve `ratatui::backend::TestBackend` render testleri bu faz sonunda yeşil kalır.

---

### Faz T2 — OpenCode Yerleşimi, Kenarlıksız Yüzeyler, Çok Satırlı Composer & Toast

#### [NEW] `src/ui/layout.rs`, `src/ui/composer.rs`
- **Header (1 satır):** `Borders::ALL` kaldırılır; `bg_elevated` arka planlı tek satırda oturum adı/ID, aktif `backend/model [reasoning]` rozeti, izin modu (`plan` / `auto-read` / `ask` / `auto-all`) ve meşgul spinner göstergesi yer alır.
- **Mesaj Akışı (Transcript):**
  - Kullanıcı mesajları: tam genişlik hafif arka plan (`bg_user`) + sol kenarda `▌` accent şeridi.
  - Asistan mesajları: temiz sol boşluklu akış, gereksiz `[assistant]` metin öneki yerine sade blok ayrımı.
  - Scroll çubuğu: sağ kenarda ince 1-sütunluk thumb göstergesi + altta floating `↓ N new` rozeti.
- **Çok Satırlı Composer (`src/ui/composer.rs`):**
  - `Enter` gönderir, `Shift+Enter` / `Alt+Enter` (veya `Ctrl+J`) yeni satır ekler; içerik satır sayısına göre composer yüksekliği otomatik `2..=6` satır arasında büyür.
  - Sol kenarda aktif izin moduna göre renklenen dikey şerit (`plan`: mavi, `auto-read`: cyan, `ask`: sarı, `auto-all`: kırmızı).
  - Altında 1 satırlık kısayol/durum şeridi (`Ctrl+P` model, `Ctrl+K` palet, `Ctrl+B` sidebar, `Shift+Tab` mod).
- **Toast Bildirimleri:**
  - Model/reasoning değişim uyarısı (C4), kopyalama, export, mod değişimi gibi kısa sistem mesajları transcript'i kirletmek yerine sağ üstte 3 saniyelik kaybolan toast kartı olarak gösterilir.

---

### Faz T3 — Birleşik Sağ Sidebar (`Ctrl+B`)

#### [NEW] `src/ui/sidebar.rs`
- Mevcut `/workers` yan çekmecesini OpenCode tarzı çok bölümlü sağ sidebar'a yükseltir (`Ctrl+B` ile aç/kapa, `area.width < 96` ise otomatik gizlenir):
  1. **Session:** backend, model, reasoning, connection (`local` / remote addr), permission mode, built-in tools policy.
  2. **Context & Cache:** token kullanımı, context doluluk çubuğu (`████░░ 21%`), prompt cache hit % (C1 verisi), tahmini maliyet.
  3. **Workers:** canlı bağlı fleet worker'ları (mevcut `FleetListSnapshot` verisi; `/workers` komutu sidebar'ı açıp Workers bölümünü yeniler).
  4. **Modified Files:** oturum boyunca `edit` tool çağrılarından toplanan değişen dosya listesi (`+eklenen -silinen` özeti).

---

### Faz T4 — Markdown, Kod Vurgulama (`pulldown-cmark` + `syntect`), Renkli Diff & Katlanabilir Tool Kartları

#### [NEW] `src/ui/markdown.rs`, `src/ui/transcript.rs`
#### [MODIFY] [Cargo.toml](file:///home/efe/projeler/mini_harness/Cargo.toml) (`pulldown-cmark` ve `syntect`, `tui` feature'ı altında `optional = true`)
- **Markdown Renderer (`src/ui/markdown.rs`):**
  - `pulldown-cmark` ile başlıklar (`#`, `##`, `###`), **kalın**, *italik*, `` `inline code` ``, madde/numaralı listeler, alıntı (`>`) ve yatay çizgiler.
  - Fenced code blokları (`syntect` varsayılan dil seti + koyu tema): arka planlı yüzey (`bg_surface`), üstte dil etiketi ve tam syntax highlighting (bilinmeyen dillerde düz metne zarif düşüş).
  - Unified diff blokları (`+`/`-`/`@@`): yumuşak yeşil/kırmızı satır vurgusu (`diff_add_bg` / `diff_del_bg`).
- **Katlanabilir Tool & Thought Kartları (`src/ui/transcript.rs`):**
  - `TranscriptEntry` genişletilir (`id`, `collapsed: bool`, `meta: Option<ToolMeta>` — tool adı, özet, süre, başarı/hata).
  - Tool çağrıları varsayılan olarak tek satırlık kompakt kart (`▸ read src/ui.rs · 12ms`), `Ctrl+E` (son/seçili tool'u aç/kapa) veya mouse tıklamasıyla detay/diff açılır (`▾`).
  - Düşünce (`Thought`) blokları varsayılan olarak kompakt katlı başlık (`▸ Thought (14 lines) · Ctrl+T`), `Ctrl+T` ile açılıp kapanır.

---

### Faz T5 — `Ctrl+K` Komut Paleti, `Ctrl+P` Picker Yenilemesi & `/model`–`/reason` Kaldırma

#### [MODIFY] [Cargo.toml](file:///home/efe/projeler/mini_harness/Cargo.toml) (`nucleo-matcher` `optional = true`, `tui` feature'ı)
#### [MODIFY] `src/ui/modals.rs`, `src/ui/commands.rs`, [repl.rs](file:///home/efe/projeler/mini_harness/src/repl.rs)
- **`Ctrl+K` Komut Paleti (OpenCode + TODO F23):**
  - Tek arama satırıyla tüm aksiyonlara fuzzy erişim (`nucleo-matcher`): model değiştir, izin modu değiştir, sidebar aç/kapa, oturum değiştir/yeni oturum, compact, thoughts aç/kapa, workers yenile, transcript export/pager, mouse capture aç/kapa, tema değiştir.
  - Her satırda aksiyon adı + kategori etiketi + sağda kısayol rozeti.
- **`Ctrl+P` Model & Reasoning Picker Yenilemesi:**
  - OpenCode tarzı arama kutulu picker (yukarı/aşağı model, sol/sağ reasoning, yazarak anında fuzzy filtre, `Tab` ile backend filtresi).
- **`/model` ve `/reason` Kaldırılması:**
  - `/model` ve `/reason` (`/reasoning`, `/effort`) komutları kaldırılır; yardım metinleri ve slash autocomplete `Ctrl+P` / `Ctrl+K` akışına göre güncellenir.

---

### Faz T6 — Testler, Kopyalama UX'i ve Slim Binary Doğrulaması

#### [MODIFY] `src/ui/mod.rs`, `src/ui/composer.rs`, [TODO.md](file:///home/efe/projeler/mini_harness/TODO.md)
- **Kopyalama UX:** OSC 52 ile son asistan yanıtını veya seçili kod bloğunu tek tuşla (`Ctrl+Y` veya komut paletinden "Copy last response") panoya kopyalama + mevcut `/mouse` toggle'ının korunması.
- **TestBackend Snapshot/Layout Testleri:** `140x42`, `100x30`, `80x24`, `50x18` terminal boyutlarında paniksiz render, sidebar auto-hide, çok satırlı composer büyüme/küçülme, collapsible tool toggle, `Ctrl+K` fuzzy filtreleme, `NO_COLOR` fallback ve toast süresi dolumu testleri.

---

## Verification Plan

### Automated Tests
Her faz sonunda (ve finalde tek komutta):
```bash
# Birim + TestBackend TUI render testleri
cargo test --lib ui::

# Tüm test paketi
cargo test

# Feature matrisi & slim worker izolasyonu (worker binary'sine TUI bağımlılığı sızmadığının kanıtı)
cargo clippy --all-targets -- -D warnings
cargo clippy --no-default-features --features worker -- -D warnings
cargo clippy --no-default-features --features client -- -D warnings
cargo clippy --no-default-features --features tui -- -D warnings
cargo tree -e normal --no-default-features --features worker | rg "ratatui|crossterm|nucleo" && echo "LEAK!" || echo "worker clean"
```

### Manual Verification
1. Geniş (`140x40`) ve dar (`80x24`) terminal pencerelerinde `mini_harness` başlatılıp header, accent-bar transcript, sağ sidebar (`Ctrl+B`), çok satırlı composer (`Shift+Enter`), toast bildirimleri görsel olarak kontrol edilir.
2. `Ctrl+K` ile komut paleti açılıp fuzzy arama ile mod/oturum/sidebar değiştirilir; `Ctrl+P` ile backend + model + `←/→` reasoning seçimi doğrulanır.
3. Kod bloğu ve `edit` diff içeren bir yanıt alınarak markdown/syntax renklendirme ve tool kartı açma/kapama (`Ctrl+E` / tıklama) kontrol edilir.
4. `NO_COLOR=1 mini_harness` ile renk fallback'inin okunaklı olduğu doğrulanır.
