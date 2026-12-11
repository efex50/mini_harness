-- Generic two-pane floating picker for the mini-harness Neovim UI.
--
-- Pure Lua, zero plugins. The picker is asynchronous: open() returns a handle
-- and selection/cancellation invoke the callbacks supplied in opts.
--
-- Focusable backend headers (opts.groups) carry a per-backend account choice.
-- on_select(item, value, reasoning, meta) receives meta.kind = 'model'|'account'.
local mh_root = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p')))
local safe = package.loaded['mh.safe'] or dofile(mh_root .. '/safe.lua')
package.loaded['mh.safe'] = safe

local model = safe.load('picker/model')
local render = safe.load('picker/render')
local preview = safe.load('picker/preview')
local keys = safe.load('picker/keys')

local M = {}

local uv = vim.uv or vim.loop
local next_id = 0

M.score = model.score
M.filter = model.filter
M.match_positions = model.match_positions
M.format_preview = preview.format_preview
M.format_reasoning_header = preview.format_reasoning_header
M.render = render.render
M.refresh_preview = preview.refresh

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
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'wipe')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'undolevels', -1)
  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'modifiable', false)
  return buf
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
  for _, item in ipairs(safe.tbl(opts.items)) do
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

local function sync_reasoning(p, prev_level)
  local entry = p.full[p.index]
  if entry and entry.header then
    -- Headers have no reasoning; remember the level for the next model row.
    p.last_level = prev_level or p.last_level
    p.reasoning_levels = nil
    return
  end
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
    p.reasoning_idx = model.clamp(p.reasoning_idx or 1, 1, #levels)
  end
end

local function carried_level(p)
  return M.selected_reasoning(p) or p.last_level
end

local function rebuild(p)
  local full = model.filter(p.items, p.query, p.groups)
  -- A search shows matches even inside folded groups.
  if p.query == '' then
    full = model.apply_fold(full, p.folded)
  end
  p.full = full
end

local function header_entry(p)
  local entry = p.full[p.index]
  if entry and entry.header and entry.focusable and model.backend_of(entry) then
    return entry, model.backend_of(entry)
  end
  return nil
end

-- Move to `idx` (when selectable), then redraw both panes.
local function focus(p, idx, prev_level)
  if idx then
    p.index = idx
    sync_reasoning(p, prev_level)
  end
  M.render(p)
  M.schedule_preview(p)
end

function M.open(opts)
  opts = safe.tbl(opts)
  next_id = next_id + 1
  local dims = M.dimensions()
  local list_buf = scratch()
  local preview_buf = scratch()
  local reasoning_levels = (type(opts.reasoning_levels) == 'table' and #opts.reasoning_levels > 0)
      and opts.reasoning_levels
    or nil
  local show_reasoning = has_any_reasoning(opts)
  local items = safe.tbl(opts.items)
  local groups = model.index_groups(opts.groups)
  local has_accounts = false
  for _, entry in ipairs(model.filter(items, '', groups)) do
    if entry.header and entry.focusable then
      has_accounts = true
      break
    end
  end

  local base_title = safe.str(opts.title, 'select')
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
  local origin_win = vim.api.nvim_get_current_win()
  local origin_tab = vim.api.nvim_get_current_tabpage()
  local list_win = vim.api.nvim_open_win(list_buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' ' .. win_title:gsub('[\r\n]', ' ') .. ' ',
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
  safe.set_wo(list_win, 'cursorline', true)
  safe.set_wo(list_win, 'wrap', false)
  safe.set_wo(list_win, 'winhl', 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder,CursorLine:MhPickerSelection')
  safe.set_wo(preview_win, 'wrap', true)
  safe.set_wo(preview_win, 'winhl', 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder')

  local p = {
    id = next_id,
    opts = opts,
    title = base_title,
    win_title = win_title,
    items = items,
    groups = groups,
    pending = {},
    folded = {},
    full = {},
    index = 1,
    offset = 0,
    query = '',
    page_size = tonumber(opts.page_size) or 10,
    reasoning_levels = reasoning_levels,
    reasoning_idx = find_level_index(reasoning_levels, opts.current_reasoning) or 1,
    origin_win = origin_win,
    origin_tab = origin_tab,
    list_buf = list_buf,
    preview_buf = preview_buf,
    list_win = list_win,
    preview_win = preview_win,
    ns = vim.api.nvim_create_namespace('mh_picker_' .. next_id),
    preview_ns = vim.api.nvim_create_namespace('mh_picker_preview_' .. next_id),
    closed = false,
    done = false,
    timer = nil,
  }

  keys.setup(p, M, { reasoning = show_reasoning, accounts = has_accounts })

  -- A float closed from outside (`:q`, `<C-w>c`) still has to answer the caller.
  p.augroup = safe.augroup('MhPicker' .. next_id)
  vim.api.nvim_create_autocmd('WinClosed', {
    group = p.augroup,
    pattern = { tostring(list_win), tostring(preview_win) },
    callback = function()
      if p.done then
        return
      end
      p.done = true
      -- Deferred: windows cannot be closed from inside this event.
      safe.schedule(function()
        M.cancel(p)
      end)
    end,
  })

  M.update(p, opts.query or '')
  M.refresh_preview(p)
  return p
end

function M.update(p, query)
  if p.closed then
    return
  end
  local prev_level = carried_level(p)
  p.query = query or ''
  rebuild(p)
  local idx = nil
  if p.query == '' and type(p.opts.current) == 'string' and p.opts.current ~= '' then
    for i, entry in ipairs(p.full) do
      if model.is_current(entry, p.opts) then
        idx = i
        break
      end
    end
  end
  -- Prefer a model row over a backend header as the initial cursor.
  if not idx then
    for i, entry in ipairs(p.full) do
      if not entry.header then
        idx = i
        break
      end
    end
  end
  p.index = idx or model.find_selectable(p.full, 1, 1) or 1
  p.offset = 0
  sync_reasoning(p, prev_level or p.opts.current_reasoning)
  M.render(p)
  M.schedule_preview(p)
end

function M.navigate(p, delta)
  if p.closed or #p.full == 0 then
    return
  end
  local prev_level = carried_level(p)
  local find = model.find_selectable
  local next_idx
  if delta == 1 then
    next_idx = find(p.full, p.index + 1, 1)
  elseif delta == -1 then
    next_idx = find(p.full, p.index - 1, -1)
  elseif delta > 1 then
    local target = model.clamp(p.index + delta, 1, #p.full)
    next_idx = find(p.full, target, 1) or find(p.full, target, -1)
  elseif delta < -1 then
    local target = model.clamp(p.index + delta, 1, #p.full)
    next_idx = find(p.full, target, -1) or find(p.full, target, 1)
  else
    next_idx = find(p.full, p.index, 1) or find(p.full, p.index, -1)
  end
  focus(p, next_idx, prev_level)
end

function M.jump(p, direction)
  if p.closed or #p.full == 0 then
    return
  end
  local prev_level = carried_level(p)
  local next_idx
  if (direction or 1) >= 0 then
    next_idx = model.find_selectable(p.full, 1, 1)
  else
    next_idx = model.find_selectable(p.full, #p.full, -1)
  end
  focus(p, next_idx, prev_level)
end

function M.page(p, direction)
  M.navigate(p, (direction or 1) * (p.page_size or 10))
end

--- Select the row clicked in the list buffer. `count` 2 confirms a model row
--- and folds a backend header.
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
  if not model.is_selectable(entry) then
    -- A plain header is a label: keep the current selection/cursor.
    safe.set_cursor(p.list_win, { p.index - p.offset, 0 })
    return nil
  end
  focus(p, idx, carried_level(p))
  if (count or 1) >= 2 then
    if entry.header then
      M.toggle_fold(p)
      return entry
    end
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
  local index = preview.chip_at(p, row, column)
  if not index then
    return nil
  end
  if p.reasoning_idx ~= index then
    p.reasoning_idx = index
    M.refresh_preview(p)
  end
  return p.reasoning_levels[index]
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

--- Mark `name` as the pending account of `backend` until <CR> commits it.
function M.set_account(p, backend, name)
  if not p or p.closed or type(backend) ~= 'string' or type(name) ~= 'string' then
    return nil
  end
  if name == model.committed(p.groups[backend]) then
    p.pending[backend] = nil
  else
    p.pending[backend] = name
  end
  M.render(p)
  M.refresh_preview(p)
  return name
end

function M.cycle_account(p, step)
  if not p or p.closed then
    return nil
  end
  local entry, backend = header_entry(p)
  if not entry then
    return nil
  end
  local current = p.pending[backend] or model.committed(entry.group)
  return M.set_account(p, backend, model.cycle_account(entry, step, current))
end

function M.choose_account(p)
  if not p or p.closed then
    return
  end
  local entry, backend = header_entry(p)
  if not entry then
    return
  end
  vim.ui.select(model.choices(entry.group), { prompt = 'account for ' .. backend }, safe.wrap(function(name)
    if name then
      M.set_account(p, backend, name)
    end
  end, 'picker account select'))
end

function M.toggle_fold(p)
  if not p or p.closed or p.query ~= '' then
    return
  end
  local entry, backend = header_entry(p)
  if not entry then
    return
  end
  p.folded[backend] = not p.folded[backend]
  rebuild(p)
  for i, row in ipairs(p.full) do
    if row.header and model.backend_of(row) == backend then
      p.index = i
      break
    end
  end
  M.render(p)
  M.refresh_preview(p)
end

--- Ask the caller for fresh quota data; `cb` accepts an account list or
--- `{ accounts = ..., auto_target = ... }`.
function M.refresh_accounts(p)
  if not p or p.closed or not p.opts.on_refresh_accounts then
    return
  end
  local backend = model.backend_of(p.full[p.index]) or p.opts.backend
  if type(backend) ~= 'string' or not p.groups[backend] then
    return
  end
  safe.call(p.opts.on_refresh_accounts, backend, safe.wrap(function(result)
    if p.closed or type(result) ~= 'table' then
      return
    end
    local group = p.groups[backend]
    local list = type(result.accounts) == 'table' and result.accounts or result
    if not vim.islist(list) then
      return
    end
    group.accounts = list
    if type(result.auto_target) == 'string' then
      group.auto_target = result.auto_target
    end
    if p.pending[backend] and not vim.tbl_contains(model.choices(group), p.pending[backend]) then
      p.pending[backend] = nil
    end
    M.render(p)
    M.refresh_preview(p)
  end, 'picker quota refresh'))
end

function M.switch_backend(p)
  if not p or p.closed then
    return
  end
  local cb = p.opts.on_switch_backend
  M.cancel(p)
  if cb then
    safe.call(cb)
  end
end

function M.schedule_preview(p)
  if p.closed then
    return
  end
  if not p.timer then
    p.timer = uv.new_timer()
  end
  p.timer:stop()
  p.timer:start(30, 0, vim.schedule_wrap(safe.wrap(function()
    if not p.closed then
      M.refresh_preview(p)
    end
  end, 'picker preview')))
end

local function commit_account(p, entry, backend)
  local account = p.pending[backend] or model.committed(entry.group)
  local item = { kind = 'account', backend = backend, account = account }
  M.close(p, {
    selected = item,
    kind = 'account',
    backend = backend,
    account = account,
    index = p.index,
    query = p.query,
  })
  if p.opts.on_select then
    safe.call(p.opts.on_select, item, nil, nil, {
      kind = 'account',
      backend = backend,
      account = account,
    })
  end
  return item
end

function M.select(p)
  if p.closed then
    return nil
  end
  local entry = p.full[p.index]
  if not model.is_selectable(entry) then
    return nil
  end
  if entry.header then
    local backend = model.backend_of(entry)
    if not backend then
      return nil
    end
    return commit_account(p, entry, backend)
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
  local backend = model.backend_of(entry) or p.opts.backend
  local group = backend and p.groups[backend]
  local meta = {
    kind = 'model',
    backend = backend,
    model = item_value(item),
    -- `account` is set only when changed; `current_account` is what was in effect.
    account = group and p.pending[backend] or nil,
    current_account = group and model.committed(group) or nil,
  }
  M.close(p, {
    selected = item,
    value = value,
    reasoning = reasoning,
    account = meta.account,
    index = p.index,
    query = p.query,
  })
  if item ~= nil and p.opts.on_select then
    safe.call(p.opts.on_select, item, value, reasoning, meta)
  end
  return item, value
end

function M.cancel(p)
  if p.closed then
    return
  end
  M.close(p, { cancelled = true, query = p.query })
  if p.opts.on_cancel then
    safe.call(p.opts.on_cancel)
  end
end

function M.close(p, result)
  if not p or p.closed then
    return
  end
  p.closed = true
  p.done = true
  p.result = result
  if p.timer then
    p.timer:stop()
    p.timer:close()
    p.timer = nil
  end
  if p.augroup then
    pcall(vim.api.nvim_del_augroup_by_id, p.augroup)
    p.augroup = nil
  end
  safe.close_win(p.list_win, true)
  safe.close_win(p.preview_win, true)
  safe.del_buf(p.list_buf)
  safe.del_buf(p.preview_buf)
  local origin_tab, origin_win = p.origin_tab, p.origin_win
  safe.schedule(function()
    local cur = vim.api.nvim_get_current_win()
    if safe.win_ok(cur) and vim.w[cur].mh_picker then
      return
    end
    if origin_tab and vim.api.nvim_tabpage_is_valid(origin_tab) then
      pcall(vim.api.nvim_set_current_tabpage, origin_tab)
    end
    if safe.win_ok(origin_win) then
      pcall(vim.api.nvim_set_current_win, origin_win)
    end
  end)
end

return M
