-- Shared helpers for the modular Volt dashboard tabs (dashboard/*.lua).
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local M = {}

local api = vim.api

function M.clamp(n, lo, hi)
  if n < lo then
    return lo
  end
  if n > hi then
    return hi
  end
  return n
end

function M.first_defined(...)
  for i = 1, select('#', ...) do
    local v = select(i, ...)
    if v ~= nil and v ~= '' then
      return v
    end
  end
  return nil
end

function M.format_value(val, fallback)
  if val == nil or val == '' then
    return fallback or '—'
  end
  if type(val) == 'boolean' then
    return val and 'on' or 'off'
  end
  return tostring(val)
end

function M.to_percent(val)
  if type(val) ~= 'number' then
    return nil
  end
  if val >= 0 and val <= 1 then
    return M.clamp(math.floor(val * 100 + 0.5), 0, 100)
  end
  return M.clamp(math.floor(val + 0.5), 0, 100)
end

function M.truncate(text, max_w)
  text = tostring(text or '')
  if max_w <= 3 or api.nvim_strwidth(text) <= max_w then
    return text
  end
  return vim.fn.strcharpart(text, 0, math.max(1, max_w - 1)) .. '…'
end

function M.invoke_cb(cb, ...)
  if type(cb) == 'function' then
    local ok, err = pcall(cb, ...)
    if not ok then
      vim.notify('volt_dashboard: ' .. tostring(err), vim.log.levels.WARN)
    end
  end
end

function M.make_button(label, hl, on_click)
  return { '[' .. label .. ']', hl or 'MhDashButton', { click = on_click } }
end

--- Joins a tag list (or scalar) into display text.
function M.tags_text(tags)
  if type(tags) == 'table' then
    return #tags > 0 and table.concat(vim.tbl_map(tostring, tags), ', ') or '—'
  end
  if tags == nil or tags == '' then
    return '—'
  end
  return tostring(tags)
end

--- Human-confirmation helper. Returns true only when the user picks "Yes".
function M.confirm(msg)
  return vim.fn.confirm(msg, '&Yes\n&No', 2) == 1
end

--- Returns the panel payload (`data`) for `name`, from `snapshot.panels[name]`.
function M.panel(snapshot, name)
  return safe.tbl(safe.tbl(safe.tbl(snapshot).panels)[name])
end

--- The table entries of a list; anything else (including a non-list) is dropped.
function M.records(list)
  return vim.tbl_filter(function(item)
    return type(item) == 'table'
  end, safe.tbl(list))
end

--- True unless the bridge explicitly reported that no admin connection exists.
function M.admin_enabled(snapshot)
  return safe.tbl(snapshot).admin_enabled ~= false
end

function M.header(title, inner_w, ui, buttons)
  local row = { { title .. '  ', 'MhDashTitle' } }
  for _, b in ipairs(safe.tbl(buttons)) do
    row[#row + 1] = b
    row[#row + 1] = { ' ' }
  end
  return {
    row,
    ui.separator('─', inner_w, 'CommentFg'),
  }
end

function M.error_line(data)
  data = safe.tbl(data)
  if type(data.error) == 'string' and data.error ~= '' then
    return { { 'error: ' .. M.truncate(data.error, 70), 'ExRed' } }
  end
  return nil
end

--- Placeholder sections for admin-only tabs when no admin connection exists.
function M.admin_placeholder(title, inner_w, ui)
  return {
    {
      name = 'admin_placeholder',
      lines = function()
        return {
          { { title, 'MhDashTitle' } },
          ui.separator('─', inner_w, 'CommentFg'),
          { { '' } },
          { { 'Admin bağlantısı yok (admin connection unavailable).', 'ExYellow' } },
          { { 'Set MINI_HARNESS_ADMIN_TOKEN / admin auth file and restart the bridge.', 'CommentFg' } },
        }
      end,
    },
  }
end

--- Highlight for a remaining-quota percentage.
function M.level_hl(pct)
  if pct == nil then
    return 'CommentFg'
  end
  if pct <= 15 then
    return 'ExRed'
  elseif pct <= 35 then
    return 'ExYellow'
  end
  return 'ExGreen'
end

function M.quota_level_hl(level)
  if level == 'crit' then
    return 'ExRed'
  elseif level == 'warn' then
    return 'ExYellow'
  elseif level == 'ok' then
    return 'ExGreen'
  end
  return 'CommentFg'
end

function M.relative_unix(ts)
  ts = tonumber(ts)
  if not ts then
    return '—'
  end
  local delta = ts - os.time()
  local abs = math.abs(delta)
  local text
  if abs < 60 then
    text = abs .. 's'
  elseif abs < 3600 then
    text = math.floor(abs / 60) .. 'm'
  elseif abs < 86400 then
    text = string.format('%dh%02dm', math.floor(abs / 3600), math.floor((abs % 3600) / 60))
  else
    text = string.format('%dd%02dh', math.floor(abs / 86400), math.floor((abs % 86400) / 3600))
  end
  return delta >= 0 and ('in ' .. text) or (text .. ' ago')
end

return M
