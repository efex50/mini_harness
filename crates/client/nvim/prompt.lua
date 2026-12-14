-- Editable multi-line prompt buffer (mh_prompt) for the mini-harness Neovim UI.
--
-- One buffer per tabpage. Vim owns editing, history navigation and completion;
-- the bridge only receives the submitted text.
local M = {}

local safe = package.loaded['mh.safe']
if not safe then
  safe = dofile(vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2)) .. '/safe.lua')
  package.loaded['mh.safe'] = safe
end

local states = {}
local config = { submit_on_enter = false, on_submit = nil, on_submit_now = nil, on_steer = nil }
local catalog = { commands = {}, args = {} }
local WINBAR = '❯ Prompt · <CR>/<M-CR> queue · <C-CR> steer · <Tab> complete'

local function state_by_buf(buf)
  for _, st in pairs(states) do
    if st.buf == buf then
      return st
    end
  end
end

local function winbar_for(buf)
  local st = buf and state_by_buf(buf) or nil
  local q = st and tonumber(st.queue_count) or 0
  if q > 0 then
    return ('❯ Prompt · Queue: %d (<Space>q) · <CR> queue · <C-CR> steer · <M-S-CR> send now'):format(q)
  end
  return WINBAR
end

--- Give a prompt window its own winbar. The window-local value wins over the
--- global chat winbar, so later redraws cannot overwrite it; `[0]` keeps it
--- from leaking to other buffers shown in the same window.
function M.decorate(win)
  local buf = safe.win_ok(win) and vim.api.nvim_win_get_buf(win) or nil
  safe.set_wo(win, 'winbar', winbar_for(buf))
end

local function notify(msg, level)
  vim.notify('mini-harness: ' .. msg, level or vim.log.levels.WARN)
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

local function get_state(tab, create)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = states[tab]
  if st and vim.api.nvim_buf_is_valid(st.buf) then
    return st
  end
  if not create then
    return nil
  end
  local buf = vim.api.nvim_create_buf(false, true)
  st = {
    tab = tab,
    buf = buf,
    history = {},
    hist_index = nil,
    draft = nil,
    queue_count = 0,
  }
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'hide')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'modifiable', true)
  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'filetype', 'mh_prompt')
  safe.set_bo(buf, 'completefunc', 'v:lua.MhComplete')
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://t%d/prompt'):format(tab))

  vim.api.nvim_create_autocmd({ 'TextChanged', 'TextChangedI' }, {
    buffer = buf,
    callback = function()
      M.resize(buf)
    end,
    desc = 'mini-harness prompt auto-grow',
  })
  vim.api.nvim_create_autocmd('BufWinEnter', {
    buffer = buf,
    callback = function()
      M.resize(buf)
    end,
    desc = 'mini-harness prompt window height',
  })
  vim.api.nvim_create_autocmd({ 'BufWinEnter', 'BufEnter' }, {
    buffer = buf,
    callback = function()
      for _, win in ipairs(vim.fn.win_findbuf(buf)) do
        M.decorate(win)
      end
    end,
    desc = 'mini-harness prompt winbar',
  })

  local function insert_newline()
    safe.feedkeys('<CR>', 'n')
  end

  local function submit()
    M.submit(buf)
  end

  local function submit_now()
    M.submit_now(buf)
  end

  local function submit_steer()
    M.submit_steer(buf)
  end

  vim.keymap.set({ 'i', 'n' }, '<C-CR>', submit_steer, { buffer = buf, silent = true, desc = 'steer prompt (immediate)' })
  vim.keymap.set('i', '<M-CR>', submit, { buffer = buf, silent = true, desc = 'queue prompt' })
  vim.keymap.set('i', '<C-s>', submit, { buffer = buf, silent = true, desc = 'queue prompt' })
  vim.keymap.set('n', '<CR>', submit, { buffer = buf, silent = true, desc = 'queue prompt' })
  vim.keymap.set({ 'i', 'n' }, '<M-S-CR>', submit_now, { buffer = buf, silent = true, desc = 'send prompt now (interrupt)' })
  vim.keymap.set({ 'i', 'n' }, '<C-S-CR>', submit_now, { buffer = buf, silent = true, desc = 'send prompt now (interrupt)' })
  vim.keymap.set('i', '<CR>', function()
    if config.submit_on_enter then
      submit()
    else
      insert_newline()
    end
  end, { buffer = buf, silent = true, desc = 'newline' })
  vim.keymap.set('i', '<S-CR>', insert_newline, { buffer = buf, silent = true, desc = 'newline' })
  vim.keymap.set('i', '<C-j>', insert_newline, { buffer = buf, silent = true, desc = 'newline' })
  local function map_history(lhs, delta, desc)
    vim.keymap.set({ 'i', 'n' }, lhs, function()
      if vim.fn.pumvisible() == 1 then
        return lhs
      end
      return ('<Cmd>lua _G.MhPromptHistory(%d, %d)<CR>'):format(delta, buf)
    end, { buffer = buf, expr = true, replace_keycodes = true, silent = true, desc = desc })
  end
  map_history('<C-p>', -1, 'previous prompt')
  map_history('<C-n>', 1, 'next prompt')
  vim.keymap.set('i', '<Tab>', function()
    M.tab_complete(buf)
  end, { buffer = buf, silent = true, desc = 'complete slash command' })

  states[tab] = st
  return st
end

function M.setup(opts)
  opts = opts or {}
  if opts.on_submit ~= nil then
    config.on_submit = opts.on_submit
  end
  if opts.on_submit_now ~= nil then
    config.on_submit_now = opts.on_submit_now
  end
  if opts.on_steer ~= nil then
    config.on_steer = opts.on_steer
  end
  if opts.submit_on_enter ~= nil then
    config.submit_on_enter = opts.submit_on_enter
  end
  if opts.catalog then
    M.apply_catalog(opts.catalog)
  end
end

function M.set_queue_count(tab, count)
  local st = get_state(tab, false)
  if not st then
    return
  end
  local n = math.max(0, tonumber(count) or 0)
  if st.queue_count == n then
    return
  end
  st.queue_count = n
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    M.decorate(win)
  end
end

function M.get(tab)
  return get_state(tab, true).buf
end

function M.state(tab)
  return get_state(tab, true)
end

function M.text(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  if not safe.buf_ok(buf) then
    return ''
  end
  return table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n')
end

function M.set_text(buf, text)
  buf = buf or vim.api.nvim_get_current_buf()
  local st = state_by_buf(buf)
  if not st then
    st = get_state(vim.api.nvim_get_current_tabpage(), true)
    buf = st.buf
  end
  safe.set_bo(buf, 'modifiable', true)
  safe.set_lines(buf, 0, -1, split_lines(safe.str(text)))
  local win = vim.fn.bufwinid(buf)
  if win ~= -1 then
    local count = vim.api.nvim_buf_line_count(buf)
    local line = vim.api.nvim_buf_get_lines(buf, count - 1, count, false)[1] or ''
    safe.set_cursor(win, { count, #line })
  end
  return buf
end

function M.clear(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  M.reset_history(buf)
  return M.set_text(buf, '')
end

function M.resize(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  if not safe.buf_ok(buf) then
    return nil
  end
  local height = math.max(3, math.min(12, vim.api.nvim_buf_line_count(buf)))
  for _, win in ipairs(vim.fn.win_findbuf(buf)) do
    pcall(vim.api.nvim_win_set_height, win, height)
    safe.set_wo(win, 'winfixheight', true)
  end
  return height
end

function M.reset_history(buf)
  local st = state_by_buf(buf)
  if st then
    st.hist_index = nil
    st.draft = nil
  end
end

function M.submit(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  local st = state_by_buf(buf) or get_state(vim.api.nvim_get_current_tabpage(), true)
  local text = M.text(st.buf)
  if vim.trim(text) == '' then
    return false
  end
  if config.on_submit then
    local ok, err = pcall(config.on_submit, st.tab, text)
    if not ok then
      notify('prompt submit failed: ' .. tostring(err), vim.log.levels.ERROR)
    end
  end
  M.reset_history(st.buf)
  M.set_text(st.buf, '')
  return true, text
end

function M.submit_now(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  local st = state_by_buf(buf) or get_state(vim.api.nvim_get_current_tabpage(), true)
  local text = M.text(st.buf)
  if vim.trim(text) == '' then
    return false
  end
  local handler = config.on_submit_now or config.on_submit
  if handler then
    local ok, err = pcall(handler, st.tab, text)
    if not ok then
      notify('prompt submit_now failed: ' .. tostring(err), vim.log.levels.ERROR)
    end
  end
  M.reset_history(st.buf)
  M.set_text(st.buf, '')
  return true, text
end

function M.submit_steer(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  local st = state_by_buf(buf) or get_state(vim.api.nvim_get_current_tabpage(), true)
  local text = M.text(st.buf)
  if vim.trim(text) == '' then
    return false
  end
  local handler = config.on_steer or config.on_submit
  if handler then
    local ok, err = pcall(handler, st.tab, text)
    if not ok then
      notify('prompt steer failed: ' .. tostring(err), vim.log.levels.ERROR)
    end
  end
  M.reset_history(st.buf)
  M.set_text(st.buf, '')
  return true, text
end

function M.apply_history(params, tab)
  local st = get_state(tab, true)
  params = params or {}
  local snapshot = params.snapshot or params.records or params.history or params.entries
  if snapshot ~= nil and snapshot ~= vim.NIL then
    st.history = {}
    if type(snapshot) ~= 'table' then
      snapshot = {}
    end
    for _, entry in ipairs(snapshot) do
      if type(entry) == 'table' then
        entry = entry.text or entry.value
      end
      if type(entry) == 'string' then
        st.history[#st.history + 1] = entry
      end
    end
    st.hist_index = nil
    st.draft = nil
  end
  local entry = params.entry or params.append or params.text or params.value
  if entry ~= nil and entry ~= vim.NIL then
    if type(entry) == 'table' then
      entry = entry.text or entry.value
    end
    if type(entry) == 'string' and entry ~= '' then
      st.history[#st.history + 1] = entry
      if #st.history > 2000 then
        table.remove(st.history, 1)
      end
    end
    st.hist_index = nil
  end
  return st.history
end

function M.history(buf)
  local st = state_by_buf(buf or vim.api.nvim_get_current_buf())
  return st and st.history or {}
end

function M.history_step(delta, buf)
  buf = buf or vim.api.nvim_get_current_buf()
  local st = state_by_buf(buf)
  if not st or #st.history == 0 then
    return nil
  end
  if st.hist_index == nil then
    st.draft = M.text(buf)
    st.hist_index = #st.history + 1
  end
  local idx = st.hist_index + delta
  idx = math.max(1, math.min(#st.history + 1, idx))
  st.hist_index = idx
  local text
  if idx == #st.history + 1 then
    text = st.draft or ''
  else
    text = st.history[idx]
  end
  M.set_text(buf, text)
  return text
end

local function normalize_command(item)
  local name
  if type(item) == 'string' then
    name = item
  elseif type(item) == 'table' then
    name = item.name or item.command or item.word
  end
  if type(name) ~= 'string' or name == '' then
    return nil
  end
  if name:sub(1, 1) ~= '/' then
    name = '/' .. name
  end
  return name
end

local function normalize_word(item)
  if type(item) == 'string' then
    return item
  end
  if type(item) == 'table' then
    local word = item.word or item.name or item.value
    if word ~= nil then
      return tostring(word)
    end
  end
  return nil
end

function M.apply_catalog(params)
  params = params or {}
  local commands, seen = {}, {}
  local function ingest(list)
    if type(list) ~= 'table' then
      return
    end
    for _, item in ipairs(list) do
      local name = normalize_command(item)
      if name and not seen[name] then
        seen[name] = true
        commands[#commands + 1] = name
      end
    end
  end
  ingest(params.commands)
  ingest(params.slash)
  ingest(params.slash_commands)
  ingest(params.items)

  local args = {}
  local function ingest_args(map)
    if type(map) ~= 'table' then
      return
    end
    for key, list in pairs(map) do
      local name = tostring(key):gsub('^/', '')
      local dest = args[name] or {}
      if type(list) == 'table' then
        for _, item in ipairs(list) do
          local word = normalize_word(item)
          if word then
            dest[#dest + 1] = word
          end
        end
      else
        local word = normalize_word(list)
        if word then
          dest[#dest + 1] = word
        end
      end
      args[name] = dest
    end
  end
  ingest_args(params.args)
  ingest_args(params.completions)
  ingest_args(params.arguments)
  if params.models then
    ingest_args({ model = params.models })
  end
  if params.modes then
    ingest_args({ mode = params.modes })
  end
  if params.backends then
    ingest_args({ backend = params.backends })
  end

  table.sort(commands)
  catalog = { commands = commands, args = args }
  return catalog
end

function M.catalog()
  return catalog
end

function M.complete_words(line, col)
  col = math.max(0, math.min(col or #line, #line))
  local before = line:sub(1, col)
  if before:match('^/%S*$') then
    local out = {}
    local prefix = before:lower()
    for _, cmd in ipairs(catalog.commands) do
      if cmd:lower():sub(1, #prefix) == prefix then
        out[#out + 1] = cmd
      end
    end
    return out, 0
  end
  local cmd, prefix = before:match('^/(%S+)%s+(.-)$')
  if cmd then
    local list = catalog.args[cmd] or catalog.args['/' .. cmd] or {}
    local out = {}
    local lower = prefix:lower()
    for _, word in ipairs(list) do
      if word:lower():sub(1, #lower) == lower then
        out[#out + 1] = word
      end
    end
    return out, #before - #prefix
  end
  return {}, col
end

function M.completefunc(findstart, base)
  local line = vim.api.nvim_get_current_line()
  local col = vim.api.nvim_win_get_cursor(0)[2]
  if findstart == 1 then
    local _, start = M.complete_words(line, col)
    return start
  end
  base = base or ''
  if base ~= '' and vim.api.nvim_get_mode().mode:sub(1, 1) == 'i'
      and (col < #base or line:sub(col - #base + 1, col) ~= base) then
    line = line:sub(1, col) .. base .. line:sub(col + 1)
    col = col + #base
  end
  local matches = M.complete_words(line, col)
  return matches
end

function M.tab_complete(buf)
  buf = buf or vim.api.nvim_get_current_buf()
  if not safe.buf_ok(buf) then
    return
  end
  local cursor = vim.api.nvim_win_get_cursor(0)
  local line = vim.api.nvim_buf_get_lines(buf, cursor[1] - 1, cursor[1], false)[1] or ''
  local before = line:sub(1, cursor[2])
  if before:match('^/%S*$') or before:match('^/%S+%s+') then
    safe.feedkeys('<C-x><C-u>', 'n')
  else
    safe.feedkeys('<Tab>', 'n')
  end
end

function M.show(tab)
  local st = get_state(tab, true)
  vim.api.nvim_win_set_buf(0, st.buf)
  M.resize(st.buf)
  return st.buf
end

function M.close(tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = states[tab]
  if not st then
    return
  end
  states[tab] = nil
  safe.del_buf(st.buf)
end

_G.MhComplete = M.completefunc
_G.MhPromptHistory = M.history_step

return M
