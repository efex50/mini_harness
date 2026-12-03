-- Generic two-pane floating picker for the mini-harness Neovim UI.
--
-- Pure Lua, zero plugins. The picker is asynchronous: open() returns a handle
-- and selection/cancellation invoke the callbacks supplied in opts.
local M = {}

local uv = vim.uv or vim.loop
local next_id = 0

vim.api.nvim_set_hl(0, 'MhPickerMatch', { link = 'Search', default = true })

-- Volt is optional: the picker must also run under `nvim --clean -u NONE`.
-- Try to initialize its palette once, then fall back to plain Neovim float
-- groups when the plugin is not on the runtimepath.
local volt_highlights = { ready = false, active = false }

local function setup_highlights()
  if volt_highlights.ready then
    return
  end
  volt_highlights.ready = true
  local loaded = pcall(require, 'volt.highlights')
  volt_highlights.active = loaded
    and vim.fn.hlexists('ExDarkBg') == 1
    and vim.fn.hlexists('ExDarkBorder') == 1

  local function link(name, volt_group, fallback)
    vim.api.nvim_set_hl(0, name, {
      link = volt_highlights.active and volt_group or fallback,
      default = true,
    })
  end

  link('MhPickerNormal', 'ExDarkBg', 'NormalFloat')
  link('MhPickerBorder', 'ExDarkBorder', 'FloatBorder')
  link('MhPickerSelection', 'ExBlack2Bg', 'CursorLine')
  link('MhPickerHeader', 'ExBlue', 'Title')
  link('MhPickerHeaderIcon', 'ExYellow', 'Title')
  link('MhPickerReasoning', 'ExLightGrey', 'Comment')
  link('MhPickerReasoningActive', 'ExGreen', 'Visual')
end

setup_highlights()

local function clamp(n, lo, hi)
  if n < lo then
    return lo
  end
  if n > hi then
    return hi
  end
  return n
end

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

--- Subsequence score. Returns nil when query is not a subsequence.
function M.score(query, text)
  if not query or query == '' then
    return 0
  end
  local q = query:lower()
  local t = (text or ''):lower()
  local qi, ti, score, prev = 1, 1, 0, -1
  while qi <= #q do
    local at = t:find(q:sub(qi, qi), ti, true)
    if not at then
      return nil
    end
    score = score + 1
    if at == prev + 1 then
      score = score + 4
    end
    local before = at > 1 and t:sub(at - 1, at - 1) or ''
    if at == 1 or before:match('[%s/_:%-%.]') then
      score = score + 6
    end
    prev = at
    ti = at + 1
    qi = qi + 1
  end
  return score - (#t - #q) * 0.01
end

local function normalize(item)
  if type(item) == 'string' then
    return { label = item, detail = '', item = item, header = false }
  end
  local label = item.label or item.name or item.value or tostring(item)
  local detail = item.detail or item.description or item.menu or ''
  return {
    label = tostring(label),
    detail = tostring(detail),
    item = item,
    header = item.header == true,
  }
end

local function is_selectable(entry)
  return entry ~= nil and not entry.header
end

local function find_selectable(full, start_idx, step)
  local n = #full
  if n == 0 then
    return nil
  end
  local i = clamp(start_idx, 1, n)
  while i >= 1 and i <= n do
    if is_selectable(full[i]) then
      return i
    end
    i = i + step
  end
  return nil
end

local function has_header_entries(entries)
  for _, entry in ipairs(entries) do
    if entry.header then
      return true
    end
  end
  return false
end

local function is_current_entry(entry, opts)
  if not entry or entry.header or type(entry.item) ~= 'table' or not opts then
    return false
  end
  local item = entry.item
  if item.active == true or item.current == true then
    return true
  end
  if type(opts.current) == 'string' and opts.current ~= '' then
    if item.id ~= opts.current and item.value ~= opts.current then
      return false
    end
    if type(item.backend) == 'string' and item.backend ~= '' and type(opts.backend) == 'string' and opts.backend ~= '' then
      return item.backend == opts.backend
    end
    return true
  end
  return false
end

--- Filter at most 5,000 items and rank by subsequence score.
function M.filter(items, query)
  local source = items or {}
  local limit = math.min(#source, 5000)
  local normalized = {}
  local has_headers = false
  for i = 1, limit do
    local entry = normalize(source[i])
    if entry.header then
      has_headers = true
    end
    normalized[i] = entry
  end
  if not query or query == '' then
    for i = 1, limit do
      normalized[i].score = 1
    end
    return normalized
  end
  if not has_headers then
    local out = {}
    for i = 1, limit do
      local entry = normalized[i]
      local score = M.score(query, entry.label .. ' ' .. entry.detail)
      if score then
        entry.score = score
        out[#out + 1] = entry
      end
    end
    table.sort(out, function(a, b)
      if a.score == b.score then
        return a.label < b.label
      end
      return a.score > b.score
    end)
    return out
  end

  local groups = {}
  local current_group = nil
  for i = 1, limit do
    local entry = normalized[i]
    if entry.header then
      current_group = { header = entry, children = {} }
      groups[#groups + 1] = current_group
    else
      if not current_group then
        current_group = { header = nil, children = {} }
        groups[#groups + 1] = current_group
      end
      local score = M.score(query, entry.label .. ' ' .. entry.detail)
      if score then
        entry.score = score
        current_group.children[#current_group.children + 1] = entry
      end
    end
  end

  local out = {}
  for _, group in ipairs(groups) do
    if #group.children > 0 then
      table.sort(group.children, function(a, b)
        if a.score == b.score then
          return a.label < b.label
        end
        return a.score > b.score
      end)
      if group.header then
        group.header.score = group.children[1].score
        out[#out + 1] = group.header
      end
      for _, child in ipairs(group.children) do
        out[#out + 1] = child
      end
    end
  end
  return out
end

local function match_positions(query, text)
  local q = query:lower()
  local t = text:lower()
  local ti, spans, current = 1, {}, nil
  for i = 1, #q do
    local at = t:find(q:sub(i, i), ti, true)
    if not at then
      return {}
    end
    if current and at == current[2] + 1 then
      current[2] = at
    else
      current = { at, at }
      spans[#spans + 1] = current
    end
    ti = at + 1
  end
  return spans
end

M.match_positions = match_positions

function M.dimensions()
  local columns, lines = vim.o.columns, vim.o.lines
  local total_w = math.max(20, math.min(columns - 4, math.floor(columns * 0.9)))
  local total_h = math.max(6, math.min(lines - 4, math.floor(lines * 0.8)))
  local row = math.max(1, math.floor((lines - total_h) / 2) - 1)
  local col = math.max(1, math.floor((columns - total_w) / 2) - 1)
  if columns >= 100 then
    local list_w = math.max(20, math.floor(total_w * 0.42))
    return {
      horizontal = true,
      total_w = total_w,
      total_h = total_h,
      list_w = list_w,
      preview_w = math.max(10, total_w - list_w - 3),
      row = row,
      col = col,
    }
  end
  local list_h = math.max(4, math.floor((total_h - 3) / 2))
  return {
    horizontal = false,
    total_w = total_w,
    total_h = total_h,
    list_w = total_w,
    preview_w = total_w,
    list_h = list_h,
    preview_h = math.max(3, total_h - list_h - 3),
    row = row,
    col = col,
  }
end

local function scratch()
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.bo[buf].modifiable = false
  return buf
end

local function set_lines(buf, lines)
  vim.bo[buf].modifiable = true
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
end

local function item_value(item)
  if type(item) == 'table' then
    return item.value or item.id or item.label or item.name
  end
  return item
end

local function has_any_reasoning(opts)
  if type(opts.reasoning_levels) == 'table' and #opts.reasoning_levels > 0 then
    return true
  end
  for _, item in ipairs(opts.items or {}) do
    if type(item) == 'table' and type(item.reasoning_levels) == 'table' and #item.reasoning_levels > 0 then
      return true
    end
  end
  return false
end

local function entry_reasoning_levels(p, entry)
  if entry and type(entry.item) == 'table' and type(entry.item.reasoning_levels) == 'table' and #entry.item.reasoning_levels > 0 then
    return entry.item.reasoning_levels
  end
  if type(p.opts.reasoning_levels) == 'table' and #p.opts.reasoning_levels > 0 then
    return p.opts.reasoning_levels
  end
  return nil
end

local function find_level_index(levels, target)
  if type(target) ~= 'string' or target == '' or type(levels) ~= 'table' then
    return nil
  end
  local lower = target:lower()
  for i, lvl in ipairs(levels) do
    if tostring(lvl):lower() == lower then
      return i
    end
  end
  return nil
end

local REASONING_PREFIX = 'Reasoning:   '
local REASONING_SUFFIX = '   (← / → to change)'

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

local function mouse_position(expected_win)
  local ok, pos = pcall(vim.fn.getmousepos)
  if not ok or type(pos) ~= 'table' then
    pos = {}
  end
  local line, column = tonumber(pos.line), tonumber(pos.column)
  local winid = tonumber(pos.winid)
  -- Synthetic input (and some GUIs) can report no/stale mouse position; fall
  -- back to the event's cursor so the mapping still behaves sensibly.
  if not line or line < 1
    or not column or column < 1
    or (expected_win and winid ~= expected_win) then
    pos.line = vim.fn.line('.')
    pos.column = vim.fn.col('.')
    pos.winid = expected_win or vim.api.nvim_get_current_win()
  end
  return pos
end

local function sync_reasoning(p, prev_level)
  local entry = p.full[p.index]
  local levels = entry_reasoning_levels(p, entry)
  p.reasoning_levels = levels
  if not levels or #levels == 0 then
    p.reasoning_idx = 1
    return
  end
  local idx = find_level_index(levels, prev_level)
  if not idx and entry and type(entry.item) == 'table' then
    local same_backend = not entry.item.backend
      or not p.opts.backend
      or entry.item.backend == p.opts.backend
    if same_backend then
      idx = find_level_index(levels, p.opts.current_reasoning)
    end
  end
  if idx then
    p.reasoning_idx = idx
  else
    p.reasoning_idx = clamp(p.reasoning_idx or 1, 1, #levels)
  end
end

function M.open(opts)
  opts = opts or {}
  next_id = next_id + 1
  local dims = M.dimensions()
  local list_buf = scratch()
  local preview_buf = scratch()
  local reasoning_levels = (type(opts.reasoning_levels) == 'table' and #opts.reasoning_levels > 0)
      and opts.reasoning_levels
    or nil
  local show_reasoning = has_any_reasoning(opts)
  local base_title = opts.title or 'select'
  local win_title = base_title
  if show_reasoning then
    local head = base_title
    if type(opts.backend) == 'string' and opts.backend ~= '' then
      head = head .. ' [' .. opts.backend .. ']'
    end
    local hints = '↑↓ model · ←→ reasoning'
    if opts.on_switch_backend then
      hints = hints .. ' · <C-b> backend'
    end
    win_title = head .. ' — ' .. hints
  end
  local list_win = vim.api.nvim_open_win(list_buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' ' .. win_title .. ' ',
    title_pos = 'center',
    width = dims.list_w,
    height = dims.horizontal and dims.total_h or dims.list_h,
    row = dims.row,
    col = dims.col,
  })
  local preview_win = vim.api.nvim_open_win(preview_buf, false, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    width = dims.preview_w,
    height = dims.horizontal and dims.total_h or dims.preview_h,
    row = dims.horizontal and dims.row or (dims.row + dims.list_h + 3),
    col = dims.horizontal and (dims.col + dims.list_w + 3) or dims.col,
  })
  vim.w[list_win].mh_picker = true
  vim.wo[list_win].cursorline = true
  vim.wo[list_win].wrap = false
  vim.wo[list_win].winhl = 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder,CursorLine:MhPickerSelection'
  vim.wo[preview_win].wrap = true
  vim.wo[preview_win].winhl = 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder'

  local reasoning_idx = find_level_index(reasoning_levels, opts.current_reasoning) or 1

  local p = {
    id = next_id,
    opts = opts,
    title = base_title,
    win_title = win_title,
    items = opts.items or {},
    full = {},
    index = 1,
    offset = 0,
    query = '',
    page_size = opts.page_size or 10,
    reasoning_levels = reasoning_levels,
    reasoning_idx = reasoning_idx,
    origin_win = vim.api.nvim_get_current_win(),
    origin_tab = vim.api.nvim_get_current_tabpage(),
    list_buf = list_buf,
    preview_buf = preview_buf,
    list_win = list_win,
    preview_win = preview_win,
    ns = vim.api.nvim_create_namespace('mh_picker_' .. next_id),
    preview_ns = vim.api.nvim_create_namespace('mh_picker_preview_' .. next_id),
    closed = false,
    timer = nil,
  }

  local function map(lhs, fn, desc)
    vim.keymap.set('n', lhs, function()
      if not p.closed then
        fn()
      end
    end, { buffer = list_buf, silent = true, nowait = true, desc = desc })
  end
  map('<CR>', function()
    M.select(p)
  end, 'select')
  map('<Esc>', function()
    M.cancel(p)
  end, 'cancel')
  map('q', function()
    M.cancel(p)
  end, 'cancel')
  map('<C-n>', function()
    M.navigate(p, 1)
  end, 'next')
  map('<C-p>', function()
    M.navigate(p, -1)
  end, 'previous')
  map('<Down>', function()
    M.navigate(p, 1)
  end, 'next')
  map('<Up>', function()
    M.navigate(p, -1)
  end, 'previous')
  map('j', function()
    M.navigate(p, 1)
  end, 'next')
  map('k', function()
    M.navigate(p, -1)
  end, 'previous')
  map('gg', function()
    M.jump(p, 1)
  end, 'first')
  map('G', function()
    M.jump(p, -1)
  end, 'last')
  map('<C-d>', function()
    M.page(p, 1)
  end, 'page down')
  map('<C-u>', function()
    M.page(p, -1)
  end, 'page up')
  map('<LeftMouse>', function()
    local pos = mouse_position(p.list_win)
    M.click(p, pos.line, 1)
  end, 'select row')
  map('<2-LeftMouse>', function()
    local pos = mouse_position(p.list_win)
    M.click(p, pos.line, 2)
  end, 'select and confirm row')
  if show_reasoning then
    map('<Left>', function()
      M.cycle_reasoning(p, -1)
    end, 'previous reasoning level')
    map('<Right>', function()
      M.cycle_reasoning(p, 1)
    end, 'next reasoning level')
    map('h', function()
      M.cycle_reasoning(p, -1)
    end, 'previous reasoning level')
    map('l', function()
      M.cycle_reasoning(p, 1)
    end, 'next reasoning level')
    vim.keymap.set('n', '<LeftMouse>', function()
      if not p.closed then
        local pos = mouse_position(p.preview_win)
        M.click_reasoning(p, pos.line, pos.column)
      end
    end, { buffer = preview_buf, silent = true, nowait = true, desc = 'select reasoning level' })
  end
  if opts.on_switch_backend then
    map('<C-b>', function()
      M.switch_backend(p)
    end, 'switch backend')
  end

  M.update(p, opts.query or '')
  M.refresh_preview(p)
  return p
end

function M.update(p, query)
  if p.closed then
    return
  end
  local prev_level = M.selected_reasoning(p)
  p.query = query or ''
  p.full = M.filter(p.items, p.query)
  local idx = nil
  if p.query == '' and type(p.opts.current) == 'string' and p.opts.current ~= '' then
    for i, entry in ipairs(p.full) do
      if is_current_entry(entry, p.opts) then
        idx = i
        break
      end
    end
  end
  p.index = idx or find_selectable(p.full, 1, 1) or 1
  p.offset = 0
  sync_reasoning(p, prev_level or p.opts.current_reasoning)
  M.render(p)
  M.schedule_preview(p)
end

function M.render(p)
  if p.closed then
    return
  end
  local total = #p.full
  local rows = math.min(200, total)
  if total == 0 then
    set_lines(p.list_buf, { '  (no matches)' })
    vim.api.nvim_buf_clear_namespace(p.list_buf, p.ns, 0, -1)
    p.offset = 0
    return
  end
  p.index = clamp(p.index, 1, total)
  if not is_selectable(p.full[p.index]) then
    p.index = find_selectable(p.full, p.index, 1) or find_selectable(p.full, p.index, -1) or p.index
  end
  if p.index < p.offset + 1 then
    p.offset = p.index - 1
  elseif p.index > p.offset + rows then
    p.offset = p.index - rows
  end
  p.offset = clamp(p.offset, 0, math.max(0, total - rows))

  local has_headers = has_header_entries(p.full)
  local header_hl
  local header_icon_hl
  if volt_highlights.active then
    header_hl = 'MhPickerHeader'
    header_icon_hl = 'MhPickerHeaderIcon'
  else
    header_hl = vim.fn.hlexists('MhAssistant') == 1 and 'MhAssistant' or 'Title'
  end
  local lines, spans, headers = {}, {}, {}
  for i = p.offset + 1, p.offset + rows do
    local entry = p.full[i]
    if entry.header then
      local line = '▾ ' .. entry.label
      lines[#lines + 1] = line
      headers[#headers + 1] = {
        row = #lines - 1,
        finish = #line,
      }
    else
      local prefix
      if has_headers then
        prefix = (i == p.index) and '  ▸ ' or '    '
      else
        prefix = (i == p.index) and '▸ ' or '  '
      end
      local marker = is_current_entry(entry, p.opts) and ' *' or ''
      local body = entry.label .. marker
      if entry.detail ~= '' then
        body = body .. '  ' .. entry.detail
      end
      lines[#lines + 1] = prefix .. body
      if p.query ~= '' then
        for _, span in ipairs(match_positions(p.query, body)) do
          spans[#spans + 1] = {
            row = #lines - 1,
            start = #prefix + span[1] - 1,
            finish = #prefix + span[2],
          }
        end
      end
    end
  end
  set_lines(p.list_buf, lines)
  vim.api.nvim_buf_clear_namespace(p.list_buf, p.ns, 0, -1)
  for _, h in ipairs(headers) do
    pcall(vim.api.nvim_buf_set_extmark, p.list_buf, p.ns, h.row, 0, {
      end_col = h.finish,
      hl_group = header_hl,
    })
    if header_icon_hl then
      pcall(vim.api.nvim_buf_set_extmark, p.list_buf, p.ns, h.row, 0, {
        end_col = math.min(4, h.finish),
        hl_group = header_icon_hl,
        priority = 10,
      })
    end
  end
  for _, span in ipairs(spans) do
    pcall(vim.api.nvim_buf_set_extmark, p.list_buf, p.ns, span.row, span.start, {
      end_col = span.finish,
      hl_group = 'MhPickerMatch',
    })
  end
  pcall(vim.api.nvim_win_set_cursor, p.list_win, { p.index - p.offset, 0 })
  pcall(function()
    vim.wo[p.list_win].winbar = ('%s  %d/%d'):format(p.title, p.index, total)
  end)
end

function M.navigate(p, delta)
  if p.closed or #p.full == 0 then
    return
  end
  local prev_level = M.selected_reasoning(p)
  local next_idx
  if delta == 1 then
    next_idx = find_selectable(p.full, p.index + 1, 1)
  elseif delta == -1 then
    next_idx = find_selectable(p.full, p.index - 1, -1)
  elseif delta > 1 then
    local target = clamp(p.index + delta, 1, #p.full)
    next_idx = find_selectable(p.full, target, 1) or find_selectable(p.full, target, -1)
  elseif delta < -1 then
    local target = clamp(p.index + delta, 1, #p.full)
    next_idx = find_selectable(p.full, target, -1) or find_selectable(p.full, target, 1)
  else
    next_idx = find_selectable(p.full, p.index, 1) or find_selectable(p.full, p.index, -1)
  end
  if next_idx then
    p.index = next_idx
    sync_reasoning(p, prev_level)
  end
  M.render(p)
  M.schedule_preview(p)
end

function M.jump(p, direction)
  if p.closed or #p.full == 0 then
    return
  end
  local prev_level = M.selected_reasoning(p)
  local next_idx
  if (direction or 1) >= 0 then
    next_idx = find_selectable(p.full, 1, 1)
  else
    next_idx = find_selectable(p.full, #p.full, -1)
  end
  if next_idx then
    p.index = next_idx
    sync_reasoning(p, prev_level)
  end
  M.render(p)
  M.schedule_preview(p)
end

function M.page(p, direction)
  M.navigate(p, (direction or 1) * (p.page_size or 10))
end

--- Select the row clicked in the list buffer. `count` 2 confirms the pick.
function M.click(p, row, count)
  if not p or p.closed then
    return nil
  end
  row = tonumber(row)
  if not row or row < 1 then
    return nil
  end
  local idx = (p.offset or 0) + row
  local entry = p.full[idx]
  if not entry then
    return nil
  end
  if entry.header then
    -- A header is a label, not a choice: keep the current selection/cursor.
    pcall(vim.api.nvim_win_set_cursor, p.list_win, {
      clamp(p.index - p.offset, 1, math.max(1, vim.api.nvim_buf_line_count(p.list_buf))),
      0,
    })
    return nil
  end
  local prev_level = M.selected_reasoning(p)
  p.index = idx
  sync_reasoning(p, prev_level)
  M.render(p)
  M.schedule_preview(p)
  if (count or 1) >= 2 then
    return M.select(p)
  end
  return entry
end

--- Select the reasoning chip clicked on the preview's `Reasoning:` line.
function M.click_reasoning(p, row, column)
  if not p or p.closed or not p.reasoning_levels or #p.reasoning_levels == 0 then
    return nil
  end
  row, column = tonumber(row), tonumber(column)
  if not row or not column then
    return nil
  end
  local lines = vim.api.nvim_buf_get_lines(p.preview_buf, 0, -1, false)
  local line = lines[row]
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
      if p.reasoning_idx ~= r.index then
        p.reasoning_idx = r.index
        M.refresh_preview(p)
      end
      return p.reasoning_levels[r.index]
    end
  end
  return nil
end

function M.selected_reasoning(p)
  if not p or not p.reasoning_levels or #p.reasoning_levels == 0 then
    return nil
  end
  return p.reasoning_levels[p.reasoning_idx]
end

function M.cycle_reasoning(p, delta)
  if not p or p.closed or not p.reasoning_levels or #p.reasoning_levels == 0 then
    return nil
  end
  local count = #p.reasoning_levels
  p.reasoning_idx = ((p.reasoning_idx - 1 + (delta or 1)) % count) + 1
  M.refresh_preview(p)
  return p.reasoning_levels[p.reasoning_idx]
end

function M.switch_backend(p)
  if not p or p.closed then
    return
  end
  local cb = p.opts.on_switch_backend
  M.cancel(p)
  if cb then
    pcall(cb)
  end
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
      lines[#lines + 1] = ('Backend:     %s  (<C-b> to switch: agy / claude / opencode)'):format(backend)
    else
      lines[#lines + 1] = ('Backend:     %s'):format(backend)
    end
  elseif p.opts.on_switch_backend then
    lines[#lines + 1] = 'Backend:     (<C-b> to switch: agy / claude / opencode)'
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
    if is_current_entry(entry, opts) then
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

--- Paint the reasoning pills so the selected chip stands out.
local function apply_reasoning_highlights(p, lines)
  if not p.preview_ns then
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

function M.refresh_preview(p)
  if p.closed then
    return
  end
  local entry = p.full[p.index]
  local text
  if entry and p.opts.preview then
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
  set_lines(p.preview_buf, lines)
  apply_reasoning_highlights(p, lines)
  pcall(vim.api.nvim_win_set_cursor, p.preview_win, { 1, 0 })
end

function M.schedule_preview(p)
  if p.closed then
    return
  end
  if not p.timer then
    p.timer = uv.new_timer()
  end
  p.timer:stop()
  p.timer:start(30, 0, vim.schedule_wrap(function()
    if not p.closed then
      M.refresh_preview(p)
    end
  end))
end

function M.select(p)
  if p.closed then
    return nil
  end
  local entry = p.full[p.index]
  if not entry or entry.header then
    return nil
  end
  local item = entry.item
  local reasoning = M.selected_reasoning(p)
  local value
  if item ~= nil then
    local base = item_value(item)
    local parts = {}
    if type(item) == 'table' and type(item.backend) == 'string' and item.backend ~= '' and item.backend ~= p.opts.backend then
      parts[#parts + 1] = 'backend:' .. item.backend
    end
    parts[#parts + 1] = tostring(base)
    if reasoning and reasoning ~= '' then
      parts[#parts + 1] = tostring(reasoning)
    end
    if #parts > 1 then
      value = table.concat(parts, ' ')
    else
      value = base
    end
  end
  M.close(p, {
    selected = item,
    value = value,
    reasoning = reasoning,
    index = p.index,
    query = p.query,
  })
  if item ~= nil and p.opts.on_select then
    pcall(p.opts.on_select, item, value, reasoning)
  end
  return item, value
end

function M.cancel(p)
  if p.closed then
    return
  end
  M.close(p, { cancelled = true, query = p.query })
  if p.opts.on_cancel then
    pcall(p.opts.on_cancel)
  end
end

function M.close(p, result)
  if not p or p.closed then
    return
  end
  p.closed = true
  p.result = result
  if p.timer then
    p.timer:stop()
    p.timer:close()
    p.timer = nil
  end
  for _, win in ipairs({ p.list_win, p.preview_win }) do
    if win and vim.api.nvim_win_is_valid(win) then
      pcall(vim.api.nvim_win_close, win, true)
    end
  end
  for _, buf in ipairs({ p.list_buf, p.preview_buf }) do
    if buf and vim.api.nvim_buf_is_valid(buf) then
      pcall(vim.api.nvim_buf_delete, buf, { force = true })
    end
  end
  local origin_tab, origin_win = p.origin_tab, p.origin_win
  vim.schedule(function()
    local cur = vim.api.nvim_get_current_win()
    if vim.api.nvim_win_is_valid(cur) and vim.w[cur].mh_picker then
      return
    end
    if origin_tab and vim.api.nvim_tabpage_is_valid(origin_tab) then
      pcall(vim.api.nvim_set_current_tabpage, origin_tab)
    end
    if origin_win and vim.api.nvim_win_is_valid(origin_win) then
      pcall(vim.api.nvim_set_current_win, origin_win)
    end
  end)
end

return M
