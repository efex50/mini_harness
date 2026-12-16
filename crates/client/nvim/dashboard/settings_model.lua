-- Pure data model for the Settings tab: rows from a `SettingsView
-- { rev, values, schema }` and field validation. No UI or RPC calls here.
local M = {}

local function field(key, section, label, help, kind, default, applies)
  return {
    key = key,
    section = section,
    label = label,
    help = help,
    kind = kind,
    default = default,
    applies = applies,
    read_only = false,
  }
end

local BOOL = { kind = 'bool' }

local function enum(...)
  return { kind = 'enum', options = { ... } }
end

-- Mirrors `harness_agent::settings::schema` (via `nvim_bridge/settings.rs`).
-- Only used to draw the tab before `settings/get` has answered; it has no `rev`,
-- so nothing is saved. Backend and reasoning choices come from the bridge schema.
M.FALLBACK_SCHEMA = {
  field('default_backend', 'Model', 'Varsayılan backend', 'Yeni oturumlarda kullanılacak backend.',
    enum('auto'), 'auto', 'next_session'),
  field('default_model', 'Model', 'Varsayılan model', 'Boş bırakılırsa backend varsayılanı kullanılır.',
    { kind = 'str', max_len = 128 }, '', 'next_session'),
  field('default_reasoning', 'Model', 'Varsayılan akıl yürütme', 'Akıl yürütme seviyesi.',
    enum('auto'), 'auto', 'next_session'),
  field('account_strategy', 'Hesaplar', 'Hesap seçme stratejisi', 'Birden çok hesap varken hangisinin seçileceği.',
    enum('failover', 'least_loaded', 'round_robin', 'highest_quota', 'cache_robin'), 'cache_robin', 'next_session'),
  field('show_thoughts', 'Görünüm', 'Düşünceleri göster', 'Ajanın düşünce akışını transkriptte gösterir.',
    BOOL, false, 'live'),
  field('rtk_condense', 'Görünüm', 'Komut çıktısını sıkıştır (rtk)', 'Shell çıktısını rtk ile kısaltır.',
    BOOL, false, 'live'),
  field('native_compact', 'Bağlam', 'Yerel /compact', 'Ajanın kendi /compact komutunu kullanır.',
    BOOL, false, 'live'),
  field('compact_stale_ttl_secs', 'Bağlam', 'Eski oturum süresi (sn)', 'Boşta kalan oturum süresi; 0 kapatır.',
    { kind = 'int', min = 0, max = 604800, step = 300 }, 172800, 'next_session'),
  field('backend_switch_replay', 'Bağlam', 'Backend değişiminde geçmişi aktar', 'Önceki konuşmayı yeni oturuma aktarır.',
    BOOL, true, 'next_session'),
  field('primer_enabled', 'Bağlam', "Proje primer'ı", 'Alt ajan istemlerine proje özetini ekler.',
    BOOL, true, 'next_session'),
  field('skills_repo', 'Skills', "Depo skill'leri", "Çalışma dizinindeki skill'lerin yüklenme kuralı.",
    enum('ask', 'on', 'off'), 'ask', 'next_session'),
}

--- 'bool' | 'enum' | 'int' | 'str' (nil for anything else).
function M.kind_of(spec)
  if type(spec) ~= 'table' then
    return nil
  end
  local kind = spec.kind
  if type(kind) == 'table' then
    kind = kind.kind
  end
  if kind == 'bool' or kind == 'enum' or kind == 'int' or kind == 'str' then
    return kind
  end
  return nil
end

local function params(spec)
  return type(spec) == 'table' and type(spec.kind) == 'table' and spec.kind or {}
end

--- True when `view` came from the bridge and can be written back.
function M.is_loaded(view)
  return type(view) == 'table' and type(view.rev) == 'string' and type(view.schema) == 'table'
end

--- Rows in schema order, grouped by section:
--- `{ type = 'section', title }` and `{ type = 'field', key, field, value }`.
function M.build_rows(view)
  view = type(view) == 'table' and view or {}
  local schema = type(view.schema) == 'table' and #view.schema > 0 and view.schema or M.FALLBACK_SCHEMA
  local values = type(view.values) == 'table' and view.values or {}

  local order, sections = {}, {}
  for _, spec in ipairs(schema) do
    if type(spec) == 'table' and type(spec.key) == 'string' and M.kind_of(spec) then
      local title = type(spec.section) == 'string' and spec.section or 'Other'
      if not sections[title] then
        sections[title] = {}
        order[#order + 1] = title
      end
      local value = values[spec.key]
      if value == nil or value == vim.NIL then
        value = spec.default
      end
      table.insert(sections[title], { type = 'field', key = spec.key, field = spec, value = value })
    end
  end

  local rows = {}
  for _, title in ipairs(order) do
    rows[#rows + 1] = { type = 'section', title = title }
    vim.list_extend(rows, sections[title])
  end
  return rows
end

--- The field row for `key`, or nil.
function M.find(view, key)
  for _, row in ipairs(M.build_rows(view)) do
    if row.type == 'field' and row.key == key then
      return row
    end
  end
  return nil
end

--- Text shown for a value.
function M.display(spec, value)
  local kind = M.kind_of(spec)
  if kind == 'bool' then
    return value == true and '☑ on' or '☐ off'
  end
  local text = (value == nil or value == '') and '—' or tostring(value)
  if kind == 'enum' then
    return '‹ ' .. text .. ' ›'
  end
  return text
end

--- Neighbouring enum option (wrapping). Returns nil when there are no options.
function M.cycle_enum(spec, current, step)
  local options = params(spec).options
  if type(options) ~= 'table' or #options == 0 then
    return nil
  end
  step = step or 1
  for i, option in ipairs(options) do
    if option == current then
      return options[((i - 1 + step) % #options) + 1]
    end
  end
  return step < 0 and options[#options] or options[1]
end

--- Returns `true, number` or `false, message`. Same rules as the bridge.
function M.validate_int(spec, raw)
  local p = params(spec)
  local text = vim.trim(tostring(raw == nil and '' or raw))
  if not text:match('^[+-]?%d+$') then
    return false, 'must be an integer'
  end
  local n = tonumber(text)
  local min, max, step = tonumber(p.min), tonumber(p.max), tonumber(p.step)
  if (min and n < min) or (max and n > max) then
    return false, ('must be between %s and %s'):format(tostring(min), tostring(max))
  end
  if step and step > 0 and (n - (min or 0)) % step ~= 0 then
    return false, ('must be a multiple of %d'):format(step)
  end
  return true, n
end

--- Returns `true, string` or `false, message`. Empty restores the default.
function M.validate_str(spec, raw)
  local text = tostring(raw == nil and '' or raw)
  local max_len = tonumber(params(spec).max_len)
  if max_len and #text > max_len then
    return false, ('is longer than %d bytes'):format(max_len)
  end
  if text:find('[%s%c]') then
    return false, 'must not contain spaces or control characters'
  end
  return true, text
end

return M
