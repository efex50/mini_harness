-- Preview pane: item details, reasoning pills and backend account details.
local mh_root = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p')))
local safe = package.loaded['mh.safe'] or dofile(mh_root .. '/safe.lua')
package.loaded['mh.safe'] = safe

local model = safe.load('picker/model')

local M = {}

local REASONING_PREFIX = 'Reasoning:   '
local REASONING_SUFFIX = '   (← / → to change)'

local function split_lines(text)
  if text == '' then
    return { '' }
  end
  local lines = {}
  for line in (text .. '\n'):gmatch('(.-)\n') do
    lines[#lines + 1] = line
  end
  return lines
end

--- Build the pill strip and the byte ranges of each reasoning chip.
--- Ranges are zero-based offsets into the returned chips string.
local function reasoning_pills(p)
  local levels = p and p.reasoning_levels
  if type(levels) ~= 'table' or #levels == 0 then
    return nil
  end
  local parts, ranges, cursor = {}, {}, 0
  for i, level in ipairs(levels) do
    if i > 1 then
      cursor = cursor + 2
    end
    local text = (i == p.reasoning_idx) and ('[' .. tostring(level) .. ']') or tostring(level)
    ranges[#ranges + 1] = { index = i, start = cursor, finish = cursor + #text }
    parts[#parts + 1] = text
    cursor = cursor + #text
  end
  return table.concat(parts, '  '), ranges
end

--- Index of the reasoning chip at a 1-based preview position, or nil.
function M.chip_at(p, row, column)
  if not safe.buf_ok(p.preview_buf) then
    return nil
  end
  local line = vim.api.nvim_buf_get_lines(p.preview_buf, 0, -1, false)[row]
  if not line or line:sub(1, #REASONING_PREFIX) ~= REASONING_PREFIX then
    return nil
  end
  local chips, ranges = reasoning_pills(p)
  if not chips then
    return nil
  end
  local at = line:find(chips, #REASONING_PREFIX + 1, true)
  if not at then
    return nil
  end
  local rel = column - at
  for _, r in ipairs(ranges) do
    if rel >= r.start and rel < r.finish then
      return r.index
    end
  end
  return nil
end

local function format_backend_switch_hint(backends)
  local names = {}
  if type(backends) == 'table' then
    for _, item in ipairs(backends) do
      local name
      if type(item) == 'string' then
        name = item
      elseif type(item) == 'table' then
        name = item.value
      end
      if type(name) == 'string' and name ~= '' then
        names[#names + 1] = name
      end
    end
  end
  if #names > 0 then
    return '(<C-b> to switch: ' .. table.concat(names, ' / ') .. ')'
  end
  return '(<C-b> to switch)'
end

function M.format_reasoning_header(p)
  if not p or not p.reasoning_levels or #p.reasoning_levels == 0 then
    return nil
  end
  local lines = {}
  local entry = p.full[p.index]
  local item_backend = entry and type(entry.item) == 'table' and type(entry.item.backend) == 'string' and entry.item.backend ~= '' and entry.item.backend or nil
  local opts_backend = (type(p.opts.backend) == 'string' and p.opts.backend ~= '') and p.opts.backend or nil
  local backend = item_backend or opts_backend
  if backend then
    if item_backend and opts_backend and item_backend ~= opts_backend then
      lines[#lines + 1] = ('Backend:     %s  (switches from %s)'):format(item_backend, opts_backend)
    elseif p.opts.on_switch_backend then
      lines[#lines + 1] = ('Backend:     %s  %s'):format(backend, format_backend_switch_hint(p.opts.backends))
    else
      lines[#lines + 1] = ('Backend:     %s'):format(backend)
    end
  elseif p.opts.on_switch_backend then
    lines[#lines + 1] = 'Backend:     ' .. format_backend_switch_hint(p.opts.backends)
  end
  local chips = reasoning_pills(p)
  if chips then
    lines[#lines + 1] = REASONING_PREFIX .. chips .. REASONING_SUFFIX
  end
  return table.concat(lines, '\n')
end

function M.format_preview(entry, opts)
  if not entry then
    return ''
  end
  local item = entry.item
  if type(item) == 'table' then
    if type(item.preview) == 'table' then
      local lines = {}
      for _, line in ipairs(item.preview) do
        lines[#lines + 1] = tostring(line)
      end
      if #lines > 0 then
        return table.concat(lines, '\n')
      end
    elseif type(item.preview) == 'string' and item.preview ~= '' then
      return item.preview
    end
    local lines = {}
    if entry.label and entry.label ~= '' then
      lines[#lines + 1] = 'Label: ' .. entry.label
    end
    if item.id ~= nil and tostring(item.id) ~= '' then
      lines[#lines + 1] = 'ID: ' .. tostring(item.id)
    elseif item.value ~= nil and tostring(item.value) ~= '' and tostring(item.value) ~= entry.label then
      lines[#lines + 1] = 'Value: ' .. tostring(item.value)
    end
    local desc = item.description or item.detail or item.menu
    if desc ~= nil and tostring(desc) ~= '' then
      lines[#lines + 1] = 'Description: ' .. tostring(desc)
    end
    if model.is_current(entry, opts) then
      lines[#lines + 1] = 'Current: yes'
    end
    if #lines > 0 then
      return table.concat(lines, '\n')
    end
  end
  if entry.detail ~= '' then
    return entry.label .. '\n\n' .. entry.detail
  end
  return entry.label
end

--- Every account of a focused backend header.
function M.format_accounts(p, entry)
  local group = entry.group
  local backend = model.backend_of(entry) or '?'
  local committed = model.committed(group)
  local pending = p.pending[backend]
  local selected = pending or committed
  local lines = {
    'Backend:     ' .. backend,
    'Selected:    ' .. selected .. (pending and ('  (pending, was ' .. committed .. ')') or ''),
    '',
    'Accounts:',
  }
  local accounts = model.accounts(group)
  for _, account in ipairs(accounts) do
    local parts = {
      (account.name == selected and '  ● ' or '  ○ ') .. account.name,
      'priority ' .. safe.str(account.priority, '-'),
      account.enabled == false and 'disabled' or 'enabled',
    }
    local badge = safe.str(account.badge)
    if badge ~= '' then
      parts[#parts + 1] = '[' .. badge .. ']'
    end
    local hint = safe.str(account.quota_hint)
    if hint ~= '' then
      parts[#parts + 1] = hint
    end
    if account.exhausted == true then
      parts[#parts + 1] = '⚠ exhausted'
    end
    lines[#lines + 1] = table.concat(parts, '  ')
  end
  if #accounts == 0 then
    lines[#lines + 1] = '  (no named accounts)'
  end
  lines[#lines + 1] = ''
  local target = safe.str(group and group.auto_target)
  lines[#lines + 1] = 'auto → ' .. (target ~= '' and target or '(decided at launch)')
  lines[#lines + 1] = ''
  lines[#lines + 1] = 'h/l cycle · a pick · <Tab> fold · <CR> apply'
    .. (p.opts.on_refresh_accounts and ' · r refresh' or '')
  return table.concat(lines, '\n')
end

--- Paint the reasoning pills so the selected chip stands out.
local function apply_reasoning_highlights(p, lines)
  if not p.preview_ns or not safe.buf_ok(p.preview_buf) then
    return
  end
  pcall(vim.api.nvim_buf_clear_namespace, p.preview_buf, p.preview_ns, 0, -1)
  if not p.reasoning_levels or #p.reasoning_levels == 0 then
    return
  end
  local chips, ranges = reasoning_pills(p)
  if not chips then
    return
  end
  for row, line in ipairs(lines) do
    if line:sub(1, #REASONING_PREFIX) == REASONING_PREFIX then
      local at = line:find(chips, #REASONING_PREFIX + 1, true)
      if at then
        local base = at - 1
        for _, r in ipairs(ranges) do
          local hl = (r.index == p.reasoning_idx) and 'MhPickerReasoningActive' or 'MhPickerReasoning'
          pcall(vim.api.nvim_buf_set_extmark, p.preview_buf, p.preview_ns, row - 1, base + r.start, {
            end_col = base + r.finish,
            hl_group = hl,
          })
        end
      end
      return
    end
  end
end

function M.refresh(p)
  if p.closed then
    return
  end
  local entry = p.full[p.index]
  local text
  if entry and entry.header and entry.focusable then
    text = M.format_accounts(p, entry)
  elseif entry and p.opts.preview then
    local ok, result = pcall(p.opts.preview, entry.item)
    if ok then
      text = result
    end
  end
  if text == nil then
    text = M.format_preview(entry, p.opts)
  end
  if type(text) == 'table' then
    text = table.concat(text, '\n')
  end
  local body = tostring(text or '')
  local header = M.format_reasoning_header(p)
  if header then
    body = body ~= '' and (header .. '\n\n' .. body) or header
  end
  local lines = split_lines(body)
  safe.set_lines(p.preview_buf, 0, -1, lines)
  apply_reasoning_highlights(p, lines)
  safe.set_cursor(p.preview_win, { 1, 0 })
end

return M
