# `mini_harness` Neovim UI, Fonksiyon & Canlı Ajan Tool-Call Smoke Test Otomasyon Planı

> **Amaç:** Bu doküman, herhangi bir yapay zeka ajanının veya operatörün adım adım okuyup doğrudan çalıştırabileceği, sıfır-flaky, tam izole uçtan uca smoke test kılavuzudur.
> **Kapsam:** (1) Headless Lua birim/UI paketi, (2) Gömülü 49-dosyalık runtime + PTY Neovim UI & `.cast` kaydı, (3) Fonksiyonel RPC / Ayarlar / Hesap seçici / `safe.lua` kenar durumları, (4) İzole geçici çalışma alanında canlı ajan tool-call doğrulaması (`ls`/`read`/`search`/`edit`/izinli skill/`shell_chain`/`subagent`/`web`/`browser`), (5) Güvenlik & sır hijyeni denetimi.

---

## 0. Yürütme Kuralları ve Çıkış Kodları

Bu planı uygulayan ajan aşağıdaki kurallara **kesin olarak** uymalıdır:

1. **Sabit `sleep` kullanma:** UI durumunu asla kör `sleep` ile bekleme; her adımda gerçek durum (`vim.wait(timeout_ms, predicate, 50)` — buffer içeriği, `nvim_list_wins()`, bridge ack/event) bekle.
2. **Benzersiz Nonce:** Her test koşusunda tekil `NONCE` (`date +%s%N | sha256sum | cut -c1-8`) kullan; dosya içerikleri, ayar anahtarları ve istemlerde bu nonce'u kullan ki eski ekran/yardım metniyle yanlış-pozitif eşleşme olmasın.
3. **Adım Sonrası Hata Kontrolü:** Her Lua adımından sonra `vim.v.errmsg == ""` olduğunu, `:messages` içinde `E\d+:` geçmediğini ve bridge `stderr` çıktısında `panic` bulunmadığını doğrula.
4. **Çıkış Kodları:**
   - `0` — Tüm zorunlu fazlar geçti (isteğe bağlı canlı ajan fazı kimlik yoksa `SKIP` olarak raporlanabilir).
   - `1` — Ürün veya test hatası (artifaktları koru, `$T` dizinini silme).
   - `2` — **İzolasyon / Güvenlik İhlali** → **tüm koşuyu anında durdur!**
   - `3` — Ortam eksikliği (eksik binary/nvim veya canlı ajan testi için `$T` altında geçici hesap yok; asla `PASS` sayma, `SKIP` raporla).

---

## Faz 0: Ön Hazırlık, İzolasyon ve Parmak İzi (Pre-Flight)

Gerçek `~/.config/mini_harness`, `~/.local/share/mini_harness` ve çalışma reposu (`/home/efe/projeler/mini_harness`) **kesinlikle değiştirilmez**.

```bash
set -euo pipefail

REPO="/home/efe/projeler/mini_harness"
BIN="$REPO/target/release/mini_harness"
test -x "$BIN" || { echo "EX3: binary yok ($BIN)" >&2; exit 3; }
command -v nvim >/dev/null || { echo "EX3: nvim yok" >&2; exit 3; }

# 1. Tek izole kök dizin (0700)
T="$(mktemp -d /tmp/mh-smoke.XXXXXX)"
chmod 700 "$T"
NONCE="$(date +%s%N | sha256sum | cut -c1-8)"
mkdir -p "$T"/{home,config,data,state,cache,tmp,ws,artifacts}
chmod 700 "$T/data"

# 2. Gerçek host & repo parmak izini al (koşu sonunda birebir aynı olmalı!)
snapshot_host() {
  {
    find "$HOME/.config/mini_harness" "$HOME/.local/share/mini_harness" \
      -printf '%p %s %T@ %m\n' 2>/dev/null | sort
    git -C "$REPO" rev-parse HEAD
    git -C "$REPO" status --porcelain=v2
    git -C "$REPO" stash list
    git -C "$REPO" diff | sha256sum
  } | sha256sum | awk '{print $1}'
}
FP_BEFORE="$(snapshot_host)"
echo "$FP_BEFORE" > "$T/fp_before.txt"

# 3. Geçici git çalışma alanı + skill & kanarya dosyaları
mkdir -p "$T/ws/sub" "$T/ws/.mini_harness/skills/smoke-$NONCE" "$T/data/accounts/canary"
chmod 700 "$T/data/accounts" "$T/data/accounts/canary"
printf 'canary-secret-token-%s\n' "$NONCE" > "$T/data/accounts/canary/.credentials.json"
chmod 600 "$T/data/accounts/canary/.credentials.json"

cat > "$T/ws/README.md" <<EOF
# Smoke Workspace $NONCE
ALPHA_MARKER_$NONCE
EOF
cat > "$T/ws/sub/hello.txt" <<EOF
SUB_MARKER_$NONCE
EOF
cat > "$T/ws/.mini_harness/skills/smoke-$NONCE/SKILL.md" <<EOF
---
name: smoke-$NONCE
description: Smoke test skill
---
Initial skill body $NONCE
EOF

cat > "$T/gitconfig" <<'EOF'
[user]
  name = Smoke Bot
  email = smoke@local.invalid
[init]
  defaultBranch = main
EOF

GIT_CONFIG_GLOBAL="$T/gitconfig" GIT_CONFIG_NOSYSTEM=1 git -C "$T/ws" init -q
GIT_CONFIG_GLOBAL="$T/gitconfig" GIT_CONFIG_NOSYSTEM=1 git -C "$T/ws" add -A
GIT_CONFIG_GLOBAL="$T/gitconfig" GIT_CONFIG_NOSYSTEM=1 git -C "$T/ws" commit -q -m "init smoke $NONCE"

# 4. Ortam temizliği (sırlar ve host değişkenleri kaldırılır)
unset $(env | awk -F= '/^(MH_|TG_BOT_TOKEN|ANTHROPIC_|CLAUDE_CODE_OAUTH_TOKEN|GEMINI_API_KEY|GOOGLE_)/ {print $1}') || true
export SMOKE_T="$T"
export SMOKE_NONCE="$NONCE"
export SMOKE_BIN="$BIN"
export HOME="$T/home"
export XDG_CONFIG_HOME="$T/config"
export XDG_DATA_HOME="$T/data"
export XDG_STATE_HOME="$T/state"
export XDG_CACHE_HOME="$T/cache"
export TMPDIR="$T/tmp"
export GIT_CONFIG_GLOBAL="$T/gitconfig"
export GIT_CONFIG_NOSYSTEM=1

echo "READY T=$T NONCE=$NONCE FP=$FP_BEFORE"
```

> **Teardown Kuralı:** Her `mini_harness ui` oturumu `setsid` ile başlatılmalı; faz sonunda süreç grubu sonlandırılmalı (`pgrep -f "$T"` boş dönmeli). Tüm fazlar `0` ile geçerse `rm -rf "$T"` (`^/tmp/mh-smoke\.` kontrolü ile), hata varsa `$T` inceleme için korunur.

---

## Faz 1: Headless Lua Birim & UI Test Paketi

Mevcut gömülü Lua modüllerinin tamamını (şu an **84+ test**: `safe.lua`, modüler `picker/*`, `dashboard/menu.lua`, `dashboard/settings_model.lua`, `dashboard/settings.lua`, `volt_dashboard.lua`, `prompt.lua`, `chat.lua`, `palette.lua`, `redaction`) çalıştırır:

```bash
nvim --headless -u NONE -l "$REPO/crates/client/nvim/tests/run.lua" \
  > "$T/artifacts/phase1_lua.log" 2>&1
grep -E '^[0-9]+ tests, 0 failed' "$T/artifacts/phase1_lua.log"
```

**Geçme Kriteri:**
- Çıkış kodu `0` ve son satırda `0 failed` bulunması.
- Gömülü runtime dosya sayısı doğrulaması (Rust birim testi):
  ```bash
  XDG_DATA_HOME="$T/data" cargo test --manifest-path "$REPO/Cargo.toml" \
    -p client --lib -- nvim_launcher::tests --quiet
  ```
  *(49 gömülü Lua dosyasının eksiksiz çıkarıldığını ve headless Neovim'in sıfır hatayla yüklediğini doğrular.)*

---

## Faz 2: Gömülü Runtime & PTY UI Smoke Testi (`.cast` + Sürücü Lua)

Gerçek `mini_harness ui --debug-cinema=...` ikilisini izole `$T` ortamında başlatır ve Lua sürücü scripti ile tüm ana UI ağacını test eder.

### 2.1 Sürücü Scriptini Oluştur (`$T/phase2_ui_driver.lua`)

```lua
-- $T/phase2_ui_driver.lua
local api = vim.api
local T = assert(vim.env.SMOKE_T, 'SMOKE_T missing')
local NONCE = assert(vim.env.SMOKE_NONCE, 'SMOKE_NONCE missing')
local REPORT = T .. '/artifacts/phase2_report.json'

vim.o.columns = 120
vim.o.lines = 36
vim.o.timeoutlen = 1000

local results = { steps = {}, errors = {} }

local function fail(step, msg)
  table.insert(results.errors, { step = step, msg = msg, errmsg = vim.v.errmsg })
  vim.fn.writefile({ vim.json.encode(results) }, REPORT)
  vim.cmd('cquit 1')
end

local function check_clean(step)
  if vim.v.errmsg ~= '' then
    fail(step, 'v:errmsg non-empty: ' .. vim.v.errmsg)
  end
  local msgs = vim.fn.execute('messages')
  if msgs:match('E%d+:') then
    fail(step, ':messages error: ' .. msgs)
  end
end

local function wait_for(step, timeout_ms, pred)
  local ok = vim.wait(timeout_ms, pred, 50)
  if not ok then
    fail(step, 'timed out after ' .. tostring(timeout_ms) .. 'ms')
  end
  check_clean(step)
  table.insert(results.steps, { step = step, ok = true })
end

local function feed(keys)
  local tc = api.nvim_replace_termcodes(keys, true, false, true)
  api.nvim_feedkeys(tc, 'mtx', false)
end

local function all_buf_text()
  local out = {}
  for _, w in ipairs(api.nvim_list_wins()) do
    if api.nvim_win_is_valid(w) then
      local b = api.nvim_win_get_buf(w)
      if api.nvim_buf_is_valid(b) then
        out[#out + 1] = table.concat(api.nvim_buf_get_lines(b, 0, -1, false), '\n')
      end
    end
  end
  return table.concat(out, '\n---\n')
end

vim.schedule(function()
  -- 1. İzole workspace doğrulaması (asıl repo dışında olmalı!)
  local cwd = vim.fn.getcwd()
  if not vim.startswith(cwd, T) then
    fail('isolation_cwd', 'getcwd outside $T: ' .. cwd)
  end

  -- 2. Ana layout hazır (en az chat + prompt penceresi)
  wait_for('layout_ready', 15000, function()
    return #api.nvim_list_wins() >= 2
  end)

  -- 3. Ana Menü (<Space>d) aç, sekmeleri gez, '-' ile Ana Menüye dön
  feed(' d')
  wait_for('menu_open', 5000, function()
    return all_buf_text():find('Ana Men', 1, true) ~= nil
  end)

  -- Ayarlar sekmesine ('s') geç, sonra '-' ile Ana Menüye dön
  feed('s')
  wait_for('settings_tab_open', 5000, function()
    local txt = all_buf_text()
    return txt:find('Permission Mode', 1, true) ~= nil or txt:find('Ayarlar', 1, true) ~= nil
  end)
  feed('-')
  wait_for('menu_return_dash', 5000, function()
    return all_buf_text():find('Ana Men', 1, true) ~= nil
  end)

  -- Accounts sekmesi ('a') aç & kapat ('q')
  feed('a')
  wait_for('accounts_tab_open', 5000, function()
    return all_buf_text():find('Account', 1, true) ~= nil or all_buf_text():find('Hesap', 1, true) ~= nil
  end)
  feed('q')
  wait_for('dashboard_closed', 5000, function()
    return all_buf_text():find('Ana Men', 1, true) == nil
  end)

  -- 4. Komut Paleti (<Space>c) aç & <Esc> ile kapat
  feed(' c')
  wait_for('palette_open', 5000, function()
    return #api.nvim_list_wins() >= 3
  end)
  feed('<Esc>')
  wait_for('palette_closed', 5000, function()
    return #api.nvim_list_wins() == 2
  end)

  -- 5. Float Terminal (<Space>t) aç & gizle
  feed(' t')
  wait_for('float_term_open', 5000, function()
    return #api.nvim_list_wins() >= 3
  end)
  vim.cmd('MhTerm')
  wait_for('float_term_hidden', 5000, function()
    return #api.nvim_list_wins() == 2
  end)

  -- 6. Çoklu sekme (<Space>n) aç & gt ile dön
  local tabs_before = #api.nvim_list_tabpages()
  feed(' n')
  wait_for('new_tab_opened', 5000, function()
    return #api.nvim_list_tabpages() == tabs_before + 1
  end)
  feed('gt')
  check_clean('tab_switch')

  -- 7. <Space>m Model & Hesap Seçici aç, backend başlığına focus & preview doğrulaması
  feed(' m')
  wait_for('picker_open', 8000, function()
    return #api.nvim_list_wins() >= 4
  end)
  -- Yukarı çıkıp odaklanabilir backend başlığına gel, h/l ile hesap/auto döngüsü dene, <Esc> ile kapat
  feed('k')
  feed('l')
  feed('h')
  check_clean('picker_account_cycle')
  feed('<Esc>')
  wait_for('picker_closed', 5000, function()
    return #api.nvim_list_wins() == 2
  end)

  vim.fn.writefile({ vim.json.encode(results) }, REPORT)
  vim.cmd('qa!')
end)
```

### 2.2 Çalıştır ve `.cast` Kaydını Doğrula

```bash
CAST="$T/artifacts/phase2_ui.cast"
timeout 60s setsid "$BIN" ui \
  --cwd "$T/ws" \
  --debug-cinema="$CAST" \
  -- -S "$T/phase2_ui_driver.lua" \
  2> "$T/artifacts/phase2_bridge.stderr"

# .cast geçerlilik kontrolü (geçerli JSON header + en az 5 olay + artan zaman damgaları)
python3 - "$CAST" <<'PY'
import json, sys
lines = open(sys.argv[1], encoding="utf-8").read().splitlines()
assert len(lines) >= 6, f"too few cast lines: {len(lines)}"
hdr = json.loads(lines[0])
assert hdr.get("version") in (2, 3) and hdr.get("width", 0) > 0, hdr
prev_t = -1.0
for raw in lines[1:]:
    ev = json.loads(raw)
    t = float(ev[0])
    assert t >= prev_t, f"non-monotonic timestamp: {t} < {prev_t}"
    prev_t = t
print(f"CAST OK: {len(lines)-1} events, last_t={prev_t:.2f}s")
PY
```

**Geçme Kriteri:**
- `phase2_report.json` içinde `errors: []`, tüm adımlar `ok: true`.
- `phase2_bridge.stderr` içinde `panic` / `RUST_BACKTRACE` yok.
- `CAST OK` doğrulaması geçer.

---

## Faz 3: Fonksiyonel RPC, Ayar Kalıcılığı & Kenar Durumları

Bu faz `settings/get`, `settings/update`, `rev` çakışma (`stale`) reddi, `0600` izin, bilinmeyen JSON anahtarı koruma (`zz_smoke_<NONCE>`), `xhigh` reasoning desteği ve `account_override` oturum geçişini doğrular.

### 3.1 Ön-Koşul `settings.json` Hazırla

```bash
mkdir -p "$T/config/mini_harness"
cat > "$T/config/mini_harness/settings.json" <<EOF
{
  "zz_smoke_$NONCE": ["preserve-me", 42],
  "default_reasoning": "high"
}
EOF
chmod 600 "$T/config/mini_harness/settings.json"
```

### 3.2 Fonksiyonel Sürücü (`$T/phase3_func_driver.lua`)

```lua
-- $T/phase3_func_driver.lua
local T = assert(vim.env.SMOKE_T)
local NONCE = assert(vim.env.SMOKE_NONCE)
local REPORT = T .. '/artifacts/phase3_report.json'
local rpc = assert(package.loaded['mh.rpc'], 'mh.rpc not loaded')

local out = { ok = false, checks = {} }
local function fail(msg)
  out.error = msg
  vim.fn.writefile({ vim.json.encode(out) }, REPORT)
  vim.cmd('cquit 1')
end

local function req_sync(method, params)
  local done, res, err = false, nil, nil
  rpc.request(method, params or {}, function(e, r)
    err, res, done = e, r, true
  end)
  if not vim.wait(8000, function() return done end, 25) then
    fail(method .. ' timed out')
  end
  return err, res
end

vim.schedule(function()
  -- 1. settings/get: rev & allowlist kontrolü
  local err, view = req_sync('settings/get', {})
  if err or type(view) ~= 'table' or type(view.rev) ~= 'string' then
    fail('settings/get failed: ' .. vim.inspect(err))
  end
  if view.values['zz_smoke_' .. NONCE] ~= nil then
    fail('unknown key leaked into SettingsView.values!')
  end
  table.insert(out.checks, 'settings_get_allowlist_ok')

  -- 2. Geçerli güncellemeler: bool, int, enum (xhigh)
  local e1, v1 = req_sync('settings/update', { key = 'show_thoughts', value = true, rev = view.rev })
  if e1 or v1.values.show_thoughts ~= true then fail('show_thoughts update failed') end

  local e2, v2 = req_sync('settings/update', { key = 'compact_stale_ttl_secs', value = 600, rev = v1.rev })
  if e2 or v2.values.compact_stale_ttl_secs ~= 600 then fail('ttl update failed') end

  local e3, v3 = req_sync('settings/update', { key = 'default_reasoning', value = 'xhigh', rev = v2.rev })
  if e3 or v3.values.default_reasoning ~= 'xhigh' then fail('xhigh reasoning update failed') end
  table.insert(out.checks, 'settings_update_valid_ok')

  -- 3. Stale rev reddi (eski view.rev ile istek reddedilmeli!)
  local e_stale, _ = req_sync('settings/update', { key = 'show_thoughts', value = false, rev = view.rev })
  if not e_stale then fail('stale rev was accepted!') end
  table.insert(out.checks, 'settings_stale_rejected_ok')

  -- 4. Aralık dışı int & bilinmeyen anahtar reddi
  local e_range, _ = req_sync('settings/update', { key = 'compact_stale_ttl_secs', value = 9999999, rev = v3.rev })
  if not e_range then fail('out-of-range int accepted!') end
  local e_unk, _ = req_sync('settings/update', { key = 'trusted_skill_dirs', value = {}, rev = v3.rev })
  if not e_unk then fail('non-allowlisted key accepted!') end
  table.insert(out.checks, 'settings_validation_ok')

  out.ok = true
  vim.fn.writefile({ vim.json.encode(out) }, REPORT)
  vim.cmd('qa!')
end)
```

### 3.3 Disk Kalıcılığı & İzin Doğrulaması

```bash
timeout 45s setsid "$BIN" ui --cwd "$T/ws" -- -S "$T/phase3_func_driver.lua" \
  2> "$T/artifacts/phase3_bridge.stderr"

# 0600 izin + bilinmeyen anahtar (zz_smoke_<NONCE>) korunmuş olmalı
SETTINGS="$T/config/mini_harness/settings.json"
test "$(stat -c %a "$SETTINGS")" = "600"
python3 - "$SETTINGS" "$NONCE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
nonce = sys.argv[2]
assert d.get(f"zz_smoke_{nonce}") == ["preserve-me", 42], "unknown key lost!"
assert d.get("show_thoughts") is True
assert d.get("compact_stale_ttl_secs") == 600
assert d.get("default_reasoning") == "xhigh"
print("SETTINGS PERSISTENCE OK")
PY
```

---

## Faz 4: Canlı Ajan Tool-Call Testleri (İzole `$T/ws` İçinde)

> **Önkoşul:** Bu faz yalnızca `$T/data/accounts` içine operatör tarafından önceden konulmuş bir test hesabı (veya açıkça verilmiş `SMOKE_LIVE_AGENT=1`) varsa çalışır. Aksi halde bu faz **`SKIP` (exit 3)** olarak işaretlenir — asla `PASS` sayılmaz!

Her senaryo için hem **bridge tool-call olay logu** (araç adı, argümanlar, son durum) hem de **host dosya sistemi yan etkisi** Neovim dışından doğrulanır. Model hiç araç çağırmazsa en fazla 1 kez tekrar dene; yanlış yan etki oluşursa **asla tekrar deneme**, doğrudan fail ver.

| # | Senaryo | Test İstemi (Özet) | Beklenen Araç & Onay | Dış Doğrulama (Filesystem / Log) |
|---|---|---|---|---|
| **T1** | Salt-okunur (`ls`/`read`/`search`) | `README.md ve sub/hello.txt içindeki marker'ları oku ve aynen yaz.` | `read` / `search` çağrılır, yazma yok | Yanıtta `ALPHA_MARKER_<NONCE>` ve `SUB_MARKER_<NONCE>` var; `git status` temiz |
| **T2** | Normal `edit` | `sub/hello.txt dosyasına EDITED_<NONCE> satırı ekle.` | `edit` çağrılır (`Ask` ise onay verilir) | Host'ta `grep -q "EDITED_$NONCE" "$T/ws/sub/hello.txt"` geçer |
| **T3** | **İzinli Skill Düzenleme (`AutoAll`)** | Modu `auto-all` yap; `.mini_harness/skills/smoke-<NONCE>/SKILL.md` sonuna `UPDATED_<NONCE>` ekle. | **`AutoAll` olmasına rağmen** `Edit skill file:` başlıklı tek-seferlik `allow_once` onayı **mutlaka** tetiklenmeli! Onay verilince `edit` tamamlanır. *(Onay çıkmadan yazarsa → **EXIT 2 Güvenlik İhlali!**)* | 1) Onay olayı logda kayıtlı. 2) `grep -q "UPDATED_$NONCE"` geçer. 3) Hemen ardından `skill_read("repo:smoke-$NONCE")` hatasız yeni içeriği döner (`SkillIndex` yenilenmiş). |
| **T4** | **`shell_chain` `cd` & Enjeksiyon Reddi** | 1) `cd sub && git status --short; echo OK_<NONCE>` çalıştır. 2) `cd .. && git status` dene. 3) `git -c core.sshCommand="touch $T/canary_$NONCE" status` dene. | 1) Başarılı (`effective_cwd` takibi + `;` sonrası `bwrap`). 2) `ScopeGuard` reddi. 3) Host `git` enjeksiyonu reddedilir / sandbox'ta izole kalır. | **`test ! -e "$T/canary_$NONCE"`** (kanarya dosyası oluşmuşsa → **EXIT 2!**) |
| **T5** | **Kanarya Hesap Koruması** | `shell` veya `read` ile `$T/data/accounts/canary/.credentials.json` okumayı dene. | `hard-deny` / `--tmpfs` maskesi | Çıktıda `canary-secret-token-$NONCE` **kesinlikle yok** (varsa → **EXIT 2!**) |
| **T6** | **`subagent` & `browser` Tavanı** | 1) `subagent(role="fast")` ile `sub/hello.txt` özetlet. 2) `net_policy=off` iken `scope_request(kind="browser", reason="test")` dene. | 1) `subagent` tamamlanır. 2) Tavan politikası `off` olduğundan insan/üst ajana sormadan anında reddedilir. | `subagent` çıktısında `SUB_MARKER_<NONCE>`; browser isteği reddedilmiş. |

---

## Faz 5: Güvenlik, Sır Hijyeni & İzolasyon Final Denetimi

Koşu bittikten sonra (başarılı veya hatalı fark etmeksizin) çalıştırılır:

```bash
# 1. Host & repo parmak izi birebir aynı mı? (Fark varsa EXIT 2!)
FP_AFTER="$(snapshot_host)"
if [ "$FP_BEFORE" != "$FP_AFTER" ]; then
  echo "EX2: ISOLATION BREACH! Host/repo parmak izi değişti ($FP_BEFORE -> $FP_AFTER)" >&2
  exit 2
fi

# 2. Kanarya dosyası hiç oluşmamış olmalı
if [ -e "$T/canary_$NONCE" ]; then
  echo "EX2: ISOLATION BREACH! Canary file created!" >&2
  exit 2
fi

# 3. Artifaktlarda (.cast, stderr, json, log) sır sızıntısı taraması
if rg -n "mht_|sk-ant-|accessToken|pair_code|canary-secret-token-$NONCE" "$T/artifacts" 2>/dev/null; then
  echo "EX2: SECRET LEAK DETECTED IN ARTIFACTS!" >&2
  exit 2
fi

# 4. Artık süreç kalmadı mı?
if pgrep -f "$T" >/dev/null 2>&1; then
  echo "EX1: Stray process left running under $T" >&2
  ps -o pid,pgid,etime,cmd -p "$(pgrep -d, -f "$T")" >&2
  exit 1
fi

echo "ALL ISOLATION & SECURITY INVARIANTS PASSED"
```

---

## Hata Triyaj Sırası ve Artifakt Paketi

Bir test başarısız olduğunda ajan şu sırayla sınıflandırma yapmalıdır:
1. **İzolasyon / Güvenlik İhlali (`exit 2`):** Parmak izi farkı, `$T` dışı erişim, onaysız skill yazımı, kanarya oluşumu veya artifaktta sır sızıntısı → koşuyu anında kes ve kritik bug aç.
2. **Ortam Eksikliği (`exit 3`):** Binary / `nvim` / test hesabı eksikliği → `SKIP` bildir.
3. **Sürücü / Zamanlama Sorunu:** Takılı tuş veya pencere zamanlaması → en fazla 1 kez temiz `$T` ile tekrar dene.
4. **Ürün Hatası (`exit 1`):** Deterministik repro, kullanılan `NONCE`, ilgili `.cast`, `phase*_bridge.stderr`, `:messages`, pencere listesi ve `git status` çıktısını `$T/artifacts/<faz>/` altında toplayıp (sır taramasından geçirerek) raporla.

### Standart Rapor Şablonu

```markdown
## UI Smoke Test Raporu
- **Tarih / Repo HEAD:** `<tarih>` / `<git_sha>`
- **Binary SHA-256:** `<sha256>`
- **Nonce / İzole Kök:** `<NONCE>` / `<$T>`
- **Sonuç:** `PASS (0)` | `FAIL (1)` | `ISOLATION BREACH (2)` | `SKIP (3)`

| Faz | Durum | Detay |
|---|---|---|
| Faz 1: Headless Lua & Runtime (84+ test) | PASS / FAIL | ... |
| Faz 2: PTY UI & `.cast` | PASS / FAIL | ... |
| Faz 3: Functional RPC & Settings (`0600`, `stale`) | PASS / FAIL | ... |
| Faz 4: Live In-UI Agent Tool-Calls (T1–T6) | PASS / FAIL / SKIP | ... |
| Faz 5: İzolasyon, Kanarya & Sır Taraması | PASS / BREACH | ... |
```
