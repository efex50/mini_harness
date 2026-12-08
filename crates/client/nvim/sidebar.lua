-- Responsive six-panel sidebar for the mini-harness Neovim UI.
--
--   >= 160 columns : 42-column split
--   100..159       : 32-column single-panel split (1..6 switch panels)
--   < 100          : 80% floating overlay
local M = {}

local PANELS = {
  'workers',
  'servers',
  'approvals',
  'recordings',
  'debug',
  'settings',
  'tokens',
  'connections',
  'audit',
}
local LABELS = {
  workers = 'Workers',
  servers = 'Servers',
  approvals = 'Approvals',
  recordings = 'Recordings',
  debug = 'Debug',
  settings = 'Settings',
  tokens = 'Tokens',
  connections = 'Connections',
  audit = 'Audit',
}
local WIDE_WIDTH = 42
local NARROW_WIDTH = 32
-- 26 display columns: fits the 32-column narrow sidebar without clipping.
local TABS = { '1W', '2S', '3A', '4R', '5L', '6⚙', '7K', '8C', '9!' }

local states = {}
local panel_hooks = {}

local function index_of(name)
  for i, panel in ipairs(PANELS) do
    if panel == name then
      return i
    end
  end
end

--- Pure layout mode so callers and tests can query it without opening a window.
function M.mode(columns)
  columns = columns or vim.o.columns
  if columns >= 160 then
    return 'wide'
  elseif columns >= 100 then
    return 'narrow'
  end
  return 'overlay'
end

function M.width(mode)
  mode = mode or M.mode()
  local widths = M.widths or {}
  if mode == 'wide' then
    return widths.wide or WIDE_WIDTH
  elseif mode == 'narrow' then
    return widths.narrow or NARROW_WIDTH
  end
  return math.max(20, math.floor(vim.o.columns * 0.8))
end

local function state_for(tab)
  return states[tab]
end

local function scratch(name, tab)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.bo[buf].modifiable = false
  vim.bo[buf].filetype = 'mh_side_' .. name
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://t%d/sidebar/%s'):format(tab, name))
  for i = 1, #PANELS do
    vim.keymap.set('n', tostring(i), function()
      M.switch(i, tab)
    end, { buffer = buf, silent = true, nowait = true, desc = 'sidebar ' .. PANELS[i] })
  end
  vim.keymap.set('n', 'q', function()
    M.close(tab)
    if M.on_dismiss then
      M.on_dismiss(tab)
    end
  end, { buffer = buf, silent = true, nowait = true, desc = 'close sidebar' })
  return buf
end

function M.set_panel(name, opts)
  assert(index_of(name), 'unknown sidebar panel ' .. tostring(name))
  panel_hooks[name] = opts
end

function M.get(name, tab)
  assert(index_of(name), 'unknown sidebar panel ' .. tostring(name))
  tab = tab or vim.api.nvim_get_current_tabpage()
  local hook = panel_hooks[name]
  if hook and hook.get_buf then
    local buf = hook.get_buf(tab)
    if buf and vim.api.nvim_buf_is_valid(buf) then
      return buf
    end
  end
  local st = state_for(tab)
  if not st then
    st = { tab = tab, bufs = {}, panel = 'workers', win = nil, overlay = false }
    states[tab] = st
  end
  local buf = st.bufs[name]
  if buf and vim.api.nvim_buf_is_valid(buf) then
    return buf
  end
  buf = scratch(name, tab)
  st.bufs[name] = buf
  if hook and hook.on_create then
    pcall(hook.on_create, buf, tab)
  end
  return buf
end

-- The active panel is highlighted, which costs no columns.
local function winbar(name)
  local parts = {}
  for i, label in ipairs(TABS) do
    parts[i] = PANELS[i] == name and ('%#TabLineSel#' .. label .. '%*') or label
  end
  return table.concat(parts, ' ')
end

--- Point an existing window at a panel buffer without leaking another tab's state.
function M.show_in(win, name, tab)
  assert(index_of(name), 'unknown sidebar panel ' .. tostring(name))
  tab = tab or vim.api.nvim_get_current_tabpage()
  if not win or not vim.api.nvim_win_is_valid(win) then
    return nil
  end
  local st = state_for(tab)
  if not st then
    st = { tab = tab, bufs = {}, panel = 'workers', win = win, overlay = false }
    states[tab] = st
  end
  local buf = M.get(name, tab)
  vim.api.nvim_win_set_buf(win, buf)
  st.win = win
  st.panel = name
  local bar = winbar(name)
  pcall(function()
    vim.wo[win].number = false
    vim.wo[win].relativenumber = false
    vim.wo[win].signcolumn = 'no'
    vim.wo[win].wrap = false
    vim.wo[win].winfixwidth = true
    vim.w[win].mh_sidebar_winbar = bar
    vim.wo[win].winbar = bar
  end)
  local hook = panel_hooks[name]
  if hook and hook.on_open then
    pcall(hook.on_open, tab, win)
  end
  return win
end

function M.open(name, tab)
  name = name or 'workers'
  assert(index_of(name), 'unknown sidebar panel ' .. tostring(name))
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = state_for(tab)
  if not st then
    st = { tab = tab, bufs = {}, panel = name, win = nil, overlay = false }
    states[tab] = st
  end
  local mode = M.mode()

  if st.win and vim.api.nvim_win_is_valid(st.win) then
    local config = vim.api.nvim_win_get_config(st.win)
    local is_float = config.relative ~= ''
    if (mode == 'overlay') == is_float then
      if not is_float then
        pcall(vim.api.nvim_win_set_width, st.win, M.width(mode))
      end
      return M.show_in(st.win, name, tab)
    end
    M.close(tab)
  end

  if mode == 'overlay' then
    local buf = M.get(name, tab)
    local width = M.width(mode)
    local height = math.max(6, math.floor(vim.o.lines * 0.8))
    local win = vim.api.nvim_open_win(buf, true, {
      relative = 'editor',
      style = 'minimal',
      border = 'rounded',
      title = ' ' .. (LABELS[name] or name) .. ' ',
      title_pos = 'center',
      width = width,
      height = height,
      row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
      col = math.max(1, math.floor((vim.o.columns - width) / 2) - 1),
    })
    st.overlay = true
    st.win = win
    st.panel = name
    local bar = winbar(name)
    pcall(function()
      vim.w[win].mh_sidebar_winbar = bar
      vim.wo[win].winbar = bar
      vim.wo[win].number = false
      vim.wo[win].wrap = false
    end)
    local hook = panel_hooks[name]
    if hook and hook.on_open then
      pcall(hook.on_open, tab, win)
    end
    return win
  end

  vim.cmd('botright vsplit')
  local win = vim.api.nvim_get_current_win()
  pcall(vim.api.nvim_win_set_width, win, M.width(mode))
  st.overlay = false
  M.show_in(win, name, tab)
  return win
end

function M.toggle(name, tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = state_for(tab)
  if st and st.win and vim.api.nvim_win_is_valid(st.win) then
    M.close(tab)
    return nil
  end
  return M.open(name, tab)
end

function M.close(tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = state_for(tab)
  if not st then
    return
  end
  if st.win and vim.api.nvim_win_is_valid(st.win) then
    pcall(vim.api.nvim_win_close, st.win, true)
  end
  st.win = nil
  st.overlay = false
end

function M.visible(tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = state_for(tab)
  return st ~= nil and st.win ~= nil and vim.api.nvim_win_is_valid(st.win)
end

function M.switch(index, tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local name = PANELS[index]
  if not name then
    return nil
  end
  local st = state_for(tab)
  if st and st.win and vim.api.nvim_win_is_valid(st.win) then
    return M.show_in(st.win, name, tab)
  end
  return M.open(name, tab)
end

function M.current_panel(tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = state_for(tab)
  return st and st.panel or nil
end

function M.buffer(name, tab)
  return M.get(name, tab)
end

function M.set_lines(name, lines, tab)
  local buf = M.get(name, tab)
  if type(lines) == 'string' then
    lines = vim.split(lines, '\n', { plain = true })
  end
  vim.bo[buf].modifiable = true
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines or { '' })
  vim.bo[buf].modifiable = false
  return buf
end

function M.relayout(tab)
  local function one(t)
    local st = state_for(t)
    if not st or not st.win or not vim.api.nvim_win_is_valid(st.win) then
      return
    end
    local mode = M.mode()
    local config = vim.api.nvim_win_get_config(st.win)
    local is_float = config.relative ~= ''
    if mode == 'overlay' then
      if not is_float then
        local name = st.panel
        M.close(t)
        M.open(name, t)
      end
    elseif is_float then
      local name = st.panel
      M.close(t)
      M.open(name, t)
    else
      pcall(vim.api.nvim_win_set_width, st.win, M.width(mode))
    end
  end
  if tab then
    one(tab)
  else
    for t in pairs(states) do
      one(t)
    end
  end
end

function M.setup(opts)
  opts = opts or {}
  M.widths = { wide = opts.wide or WIDE_WIDTH, narrow = opts.narrow or NARROW_WIDTH }
  M.on_dismiss = opts.on_dismiss or M.on_dismiss
end

vim.api.nvim_create_autocmd('VimResized', {
  callback = function()
    M.relayout()
  end,
  desc = 'mini-harness sidebar relayout',
})

M.PANELS = PANELS
M.LABELS = LABELS

return M
