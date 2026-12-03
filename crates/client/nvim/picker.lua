-- Generic two-pane floating picker for the mini-harness Neovim UI.
--
-- Pure Lua, zero plugins. The picker is asynchronous: open() returns a handle
-- and selection/cancellation invoke the callbacks supplied in opts.
local M = {}

local uv = vim.uv or vim.loop
local next_id = 0

vim.api.nvim_set_hl(0, 'MhPickerMatch', { link = 'Search', default = true })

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
    return { label = item, detail = '', item = item }
  end
  local label = item.label or item.name or item.value or tostring(item)
  local detail = item.detail or item.description or item.menu or ''
  return { label = tostring(label), detail = tostring(detail), item = item }
end

--- Filter at most 5,000 items and rank by subsequence score.
function M.filter(items, query)
  local source = items or {}
  local limit = math.min(#source, 5000)
  local out = {}
  if not query or query == '' then
    for i = 1, limit do
      local entry = normalize(source[i])
      entry.score = 1
      out[#out + 1] = entry
    end
    return out
  end
  for i = 1, limit do
    local entry = normalize(source[i])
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

function M.open(opts)
  opts = opts or {}
  next_id = next_id + 1
  local dims = M.dimensions()
  local list_buf = scratch()
  local preview_buf = scratch()
  local reasoning_levels = (type(opts.reasoning_levels) == 'table' and #opts.reasoning_levels > 0)
      and opts.reasoning_levels
    or nil
  local base_title = opts.title or 'select'
  local win_title = base_title
  if reasoning_levels then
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
  vim.wo[list_win].winhl = 'Normal:NormalFloat'
  vim.wo[preview_win].wrap = true
  vim.wo[preview_win].winhl = 'Normal:NormalFloat'

  local reasoning_idx = 1
  if reasoning_levels and type(opts.current_reasoning) == 'string' and opts.current_reasoning ~= '' then
    local target = opts.current_reasoning:lower()
    for i, lvl in ipairs(reasoning_levels) do
      if tostring(lvl):lower() == target then
        reasoning_idx = i
        break
      end
    end
  end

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
  map('<C-d>', function()
    M.page(p, 1)
  end, 'page down')
  map('<C-u>', function()
    M.page(p, -1)
  end, 'page up')
  if reasoning_levels then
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
  p.query = query or ''
  p.full = M.filter(p.items, p.query)
  p.index = 1
  p.offset = 0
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
  if p.index < p.offset + 1 then
    p.offset = p.index - 1
  elseif p.index > p.offset + rows then
    p.offset = p.index - rows
  end
  p.offset = clamp(p.offset, 0, math.max(0, total - rows))

  local lines, spans = {}, {}
  for i = p.offset + 1, p.offset + rows do
    local entry = p.full[i]
    local prefix = (i == p.index) and '▸ ' or '  '
    local body = entry.label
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
  set_lines(p.list_buf, lines)
  vim.api.nvim_buf_clear_namespace(p.list_buf, p.ns, 0, -1)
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
  p.index = clamp(p.index + delta, 1, #p.full)
  M.render(p)
  M.schedule_preview(p)
end

function M.page(p, direction)
  M.navigate(p, (direction or 1) * (p.page_size or 10))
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
  local backend = (type(p.opts.backend) == 'string' and p.opts.backend ~= '') and p.opts.backend or nil
  if backend then
    if p.opts.on_switch_backend then
      lines[#lines + 1] = ('Backend:     %s  (<C-b> to switch: agy / claude / opencode)'):format(backend)
    else
      lines[#lines + 1] = ('Backend:     %s'):format(backend)
    end
  elseif p.opts.on_switch_backend then
    lines[#lines + 1] = 'Backend:     (<C-b> to switch: agy / claude / opencode)'
  end
  local pills = {}
  for i, lvl in ipairs(p.reasoning_levels) do
    local s = tostring(lvl)
    pills[#pills + 1] = (i == p.reasoning_idx) and ('[' .. s .. ']') or s
  end
  lines[#lines + 1] = 'Reasoning:   ' .. table.concat(pills, '  ') .. '   (← / → to change)'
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
    local is_current = item.active == true
      or item.current == true
      or (
        opts
        and opts.current ~= nil
        and opts.current ~= ''
        and (item.id == opts.current or item.value == opts.current)
      )
    if is_current then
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
  set_lines(p.preview_buf, split_lines(body))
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
  local item = entry and entry.item or nil
  local reasoning = M.selected_reasoning(p)
  local value
  if item ~= nil then
    local base = item_value(item)
    if reasoning and reasoning ~= '' then
      value = tostring(base) .. ' ' .. tostring(reasoning)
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
