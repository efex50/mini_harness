-- mini-harness Neovim UI: isolated native configuration (loaded with --clean -u).
--
-- Section 5/6/8 of docs/archive/nvim_repl_ui_plan.md: one native chat + prompt layout per
-- tab, a responsive six-panel sidebar, custom tabline/winbar/statusline, and no
-- legacy prompt-scratch chat path.

-- S1: never expose a Neovim RPC server.
pcall(vim.fn.serverstop, vim.v.servername)

local source = debug.getinfo(1, 'S').source:sub(2)
local dir = vim.fs.dirname(vim.fn.fnamemodify(source, ':p'))

-- Make :checkhealth mini_harness discoverable (lua/mini_harness/health.lua).
if dir and dir ~= '' then
  if not vim.o.runtimepath:find(dir, 1, true) then
    vim.opt.runtimepath:append(dir)
  end
end

-- Isolated, single-window layout. Keep this block free of user config.
local options = {
  exrc = false,
  modeline = false,
  modelineexpr = false,
  swapfile = false,
  undofile = false,
  shadafile = 'NONE',
  showtabline = 2,
  laststatus = 3,
  splitkeep = 'screen',
  termguicolors = true,
  mouse = 'a',
  hidden = true,
  number = false,
  wrap = true,
  linebreak = true,
  splitbelow = true,
  splitright = true,
}
for name, value in pairs(options) do
  pcall(function()
    vim.o[name] = value
  end)
end
vim.g.mapleader = ' '

-- Highlight fenced code in the chat with the bundled regex syntax files; this
-- must be set before syntax/markdown.vim is first sourced.
vim.g.markdown_fenced_languages = {
  'json', 'python', 'py=python', 'rust', 'rs=rust', 'bash=sh', 'sh', 'shell=sh', 'lua',
  'javascript', 'js=javascript', 'typescript', 'ts=typescript', 'yaml', 'yml=yaml',
  'toml', 'sql', 'diff', 'go', 'c', 'cpp', 'html', 'css',
}
-- Keep highlighting correct when scrolled into the middle of a long block.
vim.g.markdown_minlines = 500
pcall(vim.cmd, 'syntax enable')

for group, link in pairs({
  MhUser = 'Title',
  MhAssistant = 'Function',
  MhTool = 'Special',
  MhInfo = 'DiagnosticInfo',
  MhOk = 'DiagnosticOk',
  MhWarn = 'DiagnosticWarn',
  MhErr = 'DiagnosticError',
  MhError = 'DiagnosticError',
  MhDebug = 'Comment',
  MhTrace = 'Comment',
  MhDim = 'Comment',
  MhCodeBlock = 'CursorLine',
  MhCodeLang = 'Pmenu',
  MhQuotaOk = 'DiagnosticOk',
  MhQuotaWarn = 'DiagnosticWarn',
  MhQuotaCrit = 'DiagnosticError',
  MhFileLink = 'Underlined',
  MhFileLinkTarget = 'Visual',
}) do
  vim.api.nvim_set_hl(0, group, { link = link, default = true })
end

local function load(name)
  local mod = package.loaded['mh.' .. name]
  if mod then
    return mod
  end
  mod = dofile(dir .. '/' .. name .. '.lua')
  package.loaded['mh.' .. name] = mod
  return mod
end

local logger = load('logger')
local safe = load('safe')
local rpc = load('rpc')
local diff = load('diff')
local file_link = load('file_link')
local chat = load('chat')
local prompt = load('prompt')
local picker = load('picker')
local sidebar = load('sidebar')
local debug = load('debug')
local cast = load('cast')
local shell = load('shell')
local health = load('health')
local store = load('store')
local volt_dashboard = load('volt_dashboard')
local float_term = load('float_term')
local palette = load('palette')

local function notify(msg, level)
  vim.notify('mini-harness: ' .. tostring(msg), level or vim.log.levels.INFO)
end

local layouts = {}
local closing_pair = {}
local tab_ids = {}
local tab_pages = {}
local active_pickers = {}
-- Last full bridge catalog per bridge tab id (prompt.lua keeps names only).
local catalogs = {}
local last_catalog
local last_workers
local workspace_root

local function key(value)
  return tostring(value)
end

local function current_tab()
  return vim.api.nvim_get_current_tabpage()
end

local function tab_id(tab)
  tab = tab or current_tab()
  return tab_ids[tab] or vim.api.nvim_tabpage_get_number(tab)
end

local function resolve_tab(id)
  if id == nil then
    return current_tab()
  end
  local page = tab_pages[key(id)]
  if page and vim.api.nvim_tabpage_is_valid(page) then
    return page
  end
  if type(id) == 'number' and vim.api.nvim_tabpage_is_valid(id) then
    return id
  end
  return current_tab()
end

local function remember_tab(page, id)
  if not page or not vim.api.nvim_tabpage_is_valid(page) or id == nil then
    return
  end
  tab_ids[page] = id
  tab_pages[key(id)] = page
end

local function info_for(tab)
  return store.tab(tab or current_tab()) or {}
end

local function apply_catalog(catalog, id)
  catalog = catalog or {}
  prompt.apply_catalog(catalog)
  last_catalog = catalog
  if id ~= nil then
    catalogs[key(id)] = catalog
  end
end

local function current_catalog()
  return catalogs[key(tab_id(current_tab()))] or last_catalog
end

local function apply_workspace_root(root)
  if not root then
    return
  end
  workspace_root = root
  file_link.setup({ workspace_root = root })
  chat.setup({ workspace_root = root })
  debug.setup({ workspace_root = root })
  shell.setup({ workspace_root = root })
end

-- Bridge-reported admin connection state (`ui/init` result `admin_enabled`).
-- nil until the bridge answers; the dashboard treats nil as enabled.
local bridge_admin_enabled = nil

-- Dashboard snapshot: per-tab status plus global log/worker stats.
local function dashboard_snapshot(tab)
  local info = store.tab(tab or current_tab())
  local snap = vim.deepcopy(type(info) == 'table' and info or {})
  local st = store.get()
  snap.log_stats = vim.deepcopy(st.log_stats)
  snap.log_errors = st.log_stats.error
  snap.log_warnings = st.log_stats.warn
  snap.workers_count = st.workers_count
  snap.admin_enabled = bridge_admin_enabled ~= false
  -- Admin panel payloads (`panel/update` data) are read by volt_dashboard via `snapshot.panels`.
  if type(info) == 'table' and type(info.panel_data) == 'table' then
    snap.panels = vim.deepcopy(info.panel_data)
  end
  if type(info) == 'table' and type(info.workers) == 'table' then
    snap.workers_list = vim.deepcopy(info.workers)
  elseif type(last_workers) == 'table' then
    snap.workers_list = vim.deepcopy(last_workers)
  end
  return snap
end

local function esc(value)
  return tostring(value or ''):gsub('%%', '%%%%'):gsub('%c', ' ')
end

local MODE_NAMES = {
  n = 'NORMAL',
  i = 'INSERT',
  v = 'VISUAL',
  V = 'V-LINE',
  ['\22'] = 'V-BLOCK',
  R = 'REPLACE',
  c = 'COMMAND',
  t = 'TERMINAL',
}

local function mode_name()
  local mode = vim.api.nvim_get_mode().mode
  return MODE_NAMES[mode] or mode:upper()
end

-- Custom line renderers & live activity store -------------------------------

store.setup({
  on_activity = function(tab, text)
    if type(tab) == 'number' and vim.api.nvim_tabpage_is_valid(tab) then
      chat.set_activity(tab, text)
    end
  end,
  current_tab = current_tab,
})

local function status_label(tab)
  if not store.is_active(tab) then
    return 'idle'
  end
  return ('%s %s %.1fs'):format(store.spinner_frame(), store.phase(tab), store.elapsed(tab))
end

function _G.MhTabline()
  local parts = {}
  local current = current_tab()
  for _, tab in ipairs(vim.api.nvim_list_tabpages()) do
    local number = vim.api.nvim_tabpage_get_number(tab)
    local file_meta = vim.t[tab].mh_file_link
    local label
    if type(file_meta) == 'table' and file_meta.label then
      local mode_tag = file_meta.readonly and 'RO' or 'EDIT'
      local marker = tab == current and '●' or '○'
      label = ('[%d %s·%s %s]'):format(number, esc(file_meta.label), mode_tag, marker)
    else
      local info = info_for(tab)
      local server = info.server or info.profile or info.target or 'local'
      local model = info.model or 'model'
      local active = store.is_active(tab)
      local marker
      if active then
        marker = store.spinner_frame() .. ((tab ~= current and info.unread) and '•' or '')
      elseif tab ~= current and info.unread then
        marker = '•'
      elseif tab == current then
        marker = '●'
      else
        marker = '○'
      end
      label = ('[%d %s·%s %s]'):format(number, esc(server), esc(model), marker)
    end
    if tab == current then
      parts[#parts + 1] = '%#TabLineSel# ' .. label .. ' %#TabLine#'
    else
      parts[#parts + 1] = ('%%%dT '):format(number) .. label .. ' '
    end
  end
  return table.concat(parts, '') .. '%T'
end

function _G.MhWinbar()
  local w = tonumber(vim.g.statusline_winid) or 0
  local wbuf = (w ~= 0 and vim.api.nvim_win_is_valid(w))
      and vim.api.nvim_win_get_buf(w)
    or vim.api.nvim_get_current_buf()
  local ro = vim.b[wbuf].mh_file_link_readonly
  if ro ~= nil then
    local path = vim.b[wbuf].mh_file_link_path or vim.api.nvim_buf_get_name(wbuf)
    local name = path ~= '' and vim.fs.basename(path) or 'file'
    local tag = ro and '[RO] │ e / :MhEditFile to edit │ q close' or '[EDIT]'
    return (' %s %s %%='):format(esc(name), tag)
  end
  local tab = current_tab()
  local info = info_for(tab)
  local pieces = {
    esc(info.target or info.server or info.profile or 'local'),
    esc(info.model or 'model'),
  }
  local qsrc = info.quota_source
  if type(qsrc) == 'string' and qsrc ~= '' then
    pieces[#pieces + 1] = '⚡' .. esc(qsrc)
  end
  pieces[#pieces + 1] = esc(info.mode or info.permission_mode or 'auto-read')
  pieces[#pieces + 1] = status_label(tab)
  local tokens = info.tokens or info.token_count or info.usage
  if tokens ~= nil and tokens ~= '' then
    pieces[#pieces + 1] = esc(tokens) .. ' tok'
  end
  return ' ' .. table.concat(pieces, ' │ ') .. ' %='
end

-- Quota text and level arrive pre-rendered from the bridge; Lua only shows them.
local QUOTA_HL = {
  ok = 'MhQuotaOk',
  warn = 'MhQuotaWarn',
  crit = 'MhQuotaCrit',
}

local function quota_segment(info)
  local summary = info.quota_summary
  if type(summary) ~= 'string' or summary == '' then
    return ''
  end
  local group = QUOTA_HL[info.quota_level] or QUOTA_HL.ok
  return ('%%#%s#%s%%* │ '):format(group, (esc(summary)))
end

local function queued_count(info)
  if type(info.queued_items) == 'table' then
    return #info.queued_items
  end
  return tonumber(info.queued) or 0
end

function _G.MhStatusline()
  local st = store.get()
  local info = info_for(current_tab())
  local workers = st.workers_count
  if type(info.workers) == 'number' then
    workers = info.workers
  elseif type(info.workers) == 'table' then
    workers = #info.workers
  end
  local queued = queued_count(info)
  local queued_segment = queued > 0 and ('Q:%d │ '):format(queued) or ''
  return (' %s │ W:%d │ E:%d W:%d │ '):format(
    mode_name(),
    tonumber(workers) or 0,
    tonumber(st.log_stats.error) or 0,
    tonumber(st.log_stats.warn) or 0
  ) .. queued_segment .. quota_segment(info) .. '<Space>? help · /exit ' .. '%='
end

vim.o.tabline = '%!v:lua.MhTabline()'
vim.o.winbar = '%!v:lua.MhWinbar()'
vim.o.statusline = '%!v:lua.MhStatusline()'

-- Native per-tab layout -----------------------------------------------------

local function valid_win(win, tab)
  return win ~= nil and win ~= 0 and vim.api.nvim_win_is_valid(win)
    and vim.api.nvim_win_get_tabpage(win) == tab
end

local function ensure_layout(tab)
  tab = tab or current_tab()
  if tab ~= current_tab() then
    return layouts[tab]
  end
  local st = layouts[tab]
  if st and valid_win(st.chat, tab) and valid_win(st.prompt, tab) then
    return st
  end

  local cbuf = chat.get(tab)
  local pbuf = prompt.get(tab)
  local cwin = vim.fn.bufwinid(cbuf)
  local pwin = vim.fn.bufwinid(pbuf)

  if cwin == -1 then
    cwin = vim.api.nvim_get_current_win()
    vim.api.nvim_win_set_buf(cwin, cbuf)
  end
  if pwin == -1 then
    vim.api.nvim_set_current_win(cwin)
    vim.cmd('botright split')
    pwin = vim.api.nvim_get_current_win()
    vim.api.nvim_win_set_buf(pwin, pbuf)
  end

  chat.decorate(cwin)
  prompt.decorate(pwin)
  prompt.resize(pbuf)
  pcall(function()
    vim.wo[cwin].number = false
    vim.wo[cwin].relativenumber = false
    vim.wo[pwin].number = false
    vim.wo[pwin].relativenumber = false
    vim.wo[pwin].signcolumn = 'no'
    vim.wo[pwin].winfixheight = true
  end)

  st = { tab = tab, chat = cwin, prompt = pwin }
  layouts[tab] = st
  vim.api.nvim_set_current_win(pwin)
  return st
end

-- Return focus to this tab's prompt after a panel or menu closes.
local function focus_prompt_window()
  local win = vim.fn.bufwinid(prompt.get(current_tab()))
  if win ~= -1 then
    vim.api.nvim_set_current_win(win)
  end
end

-- Writing keys pressed in the chat: jump to the prompt, reopening it if closed.
local function write_in_prompt(tab, kind)
  local pbuf = prompt.get(tab)
  if vim.fn.bufwinid(pbuf) == -1 then
    layouts[tab] = nil
    ensure_layout(tab)
  end
  focus_prompt_window()
  if kind == 'o' or kind == 'O' then
    local lines = vim.api.nvim_buf_get_lines(pbuf, 0, -1, false)
    local non_empty = #lines > 1 or (#lines == 1 and lines[1] ~= '')
    if non_empty then
      if kind == 'o' then
        local last = #lines
        vim.api.nvim_buf_set_lines(pbuf, last, last, false, { '' })
        pcall(vim.api.nvim_win_set_cursor, 0, { last + 1, 0 })
      else
        vim.api.nvim_buf_set_lines(pbuf, 0, 0, false, { '' })
        pcall(vim.api.nvim_win_set_cursor, 0, { 1, 0 })
      end
      prompt.resize(pbuf)
    end
  end
  if kind == 'a' or kind == 'A' or kind == 'o' or kind == 'O' then
    vim.cmd('startinsert!')
  else
    vim.cmd('startinsert')
  end
end

-- Inbound bridge events -----------------------------------------------------

local on_view_patch, on_panel_update, on_status_update

local function block_exists(tab, id)
  return chat.state(tab).blocks[id] ~= nil
end

local function apply_op(op, tab)
  op = op or {}
  local kind = op.op or op.type or op.action
  if kind == 'clear' or kind == 'reset' then
    chat.clear(tab)
    return true
  end
  if kind == 'snapshot' then
    if type(op.blocks) == 'table' then
      for _, block in ipairs(op.blocks) do
        local id = block.id or block.block_id
        if id then
          chat.begin_block(id, block, tab)
          if block.text then
            chat.append(id, block.text, tab)
          end
        end
      end
    end
    return true
  end

  local id = op.id or op.block_id or op.key
  if not id then
    return false
  end
  if kind == 'begin' or kind == 'block' then
    chat.begin_block(id, {
      kind = op.block_kind or op.role or op.item_kind or op.kind,
      title = op.title,
      prefenced = op.prefenced == true,
      model = op.model,
      time = op.time,
      tokens = op.tokens or op.tok,
      hl = op.hl,
    }, tab)
    local text = op.text or op.content
    if text ~= nil and text ~= '' then
      chat.append(id, text, tab)
    end
    return true
  end
  if kind == 'title' then
    chat.set_title(id, op.title, tab)
    return true
  end
  if kind == 'set' or kind == 'replace' then
    if not block_exists(tab, id) then
      chat.begin_block(id, { kind = op.block_kind or op.role or op.kind }, tab)
    end
    chat.set_text(id, op.text or op.content or '', tab)
    return true
  end
  if kind == 'finish' or kind == 'end' or kind == 'done' then
    chat.finish(id, tab)
    return true
  end

  -- append / delta (also the fallback for {id, text} patches)
  if not block_exists(tab, id) then
    chat.begin_block(id, {
      kind = op.block_kind or op.role or op.item_kind or (kind ~= 'append' and kind ~= 'delta' and op.kind) or nil,
      model = op.model,
      time = op.time,
      tokens = op.tokens or op.tok,
    }, tab)
  end
  local text = op.text or op.delta or op.content or ''
  if text ~= '' then
    chat.append(id, text, tab)
  end
  if op.finished or op.done then
    chat.finish(id, tab)
  end
  return true
end

local function apply_blocks(blocks, tab)
  chat.clear(tab)
  for _, block in ipairs(safe.tbl(blocks)) do
    block = safe.tbl(block)
    local id = block.id or block.block_id or block.key
    if id then
      chat.begin_block(id, {
        kind = block.kind or block.role,
        title = block.title,
        prefenced = block.prefenced == true,
        model = block.model,
        time = block.time,
        tokens = block.tokens or block.tok,
        hl = block.hl,
      }, tab)
      local text = block.text or block.content or ''
      if block.finished or block.done then
        chat.set_text(id, text, tab)
        chat.finish(id, tab)
      elseif text ~= '' then
        chat.append(id, text, tab)
      end
    end
  end
end

local function replace_chat_lines(tab, start_row, end_row, lines)
  local buf = chat.get(tab)
  safe.set_lines(buf, tonumber(start_row) or 0, tonumber(end_row) or -1, lines or { '' })
  safe.set_bo(buf, 'modifiable', false)
  chat.refresh_links(tab)
end

local function op_streaming_state(op, tab)
  if type(op) ~= 'table' then
    return nil
  end
  local kind = op.op or op.type or op.action
  if kind == 'clear' or kind == 'reset' then
    return false
  end
  local id = op.id or op.block_id or op.key
  local bk = op.block_kind or op.role or op.item_kind or op.kind
  if bk == 'user' then
    return nil
  end
  if id and not bk then
    local existing = chat.state(tab).blocks[id]
    if existing and existing.kind == 'user' then
      return nil
    end
  end
  if kind == 'finish' or kind == 'end' or kind == 'done' or op.finished or op.done then
    return false
  end
  if kind == 'begin' or kind == 'block' or kind == 'delta' or kind == 'append' or id ~= nil then
    return true
  end
  return nil
end

function on_view_patch(params)
  params = safe.tbl(params)
  local tab = resolve_tab(params.tab)
  if params.panel and params.panel ~= 'chat' then
    on_panel_update(params)
    return
  end
  local stream_state = nil
  if params.clear == true then
    chat.clear(tab)
    stream_state = false
  end
  if type(params.blocks) == 'table' then
    apply_blocks(params.blocks, tab)
    for _, block in ipairs(params.blocks) do
      local s = op_streaming_state(block, tab)
      if s ~= nil then
        stream_state = s
      end
    end
  elseif type(params.ops) == 'table' then
    for _, op in ipairs(params.ops) do
      apply_op(op, tab)
      local s = op_streaming_state(op, tab)
      if s ~= nil then
        stream_state = s
      end
    end
  elseif params.op or params.type or params.action then
    apply_op(params, tab)
    stream_state = op_streaming_state(params, tab)
  elseif params.id or params.block_id then
    apply_op(params, tab)
    stream_state = op_streaming_state(params, tab)
  elseif type(params.lines) == 'table' then
    replace_chat_lines(tab, params.start, params['end'], params.lines)
  end
  if stream_state ~= nil then
    store.dispatch({ type = 'tab_streaming', tab = tab, streaming = stream_state })
  end
end

-- Quota fields sent at the top level of a snapshot (outside `status`).
local function top_level_quota(params)
  local out = {}
  if params.quota_summary ~= nil then
    out.quota_summary = params.quota_summary
  end
  if params.quota_level ~= nil then
    out.quota_level = params.quota_level
  end
  return next(out) and out or nil
end

local function on_view_snapshot(params)
  params = safe.tbl(params)
  local tab = resolve_tab(params.tab)
  if type(params.blocks) == 'table' then
    apply_blocks(params.blocks, tab)
  elseif type(params.lines) == 'table' then
    replace_chat_lines(tab, 0, -1, params.lines)
  elseif type(params.text) == 'string' then
    replace_chat_lines(tab, 0, -1, vim.split(params.text, '\n', { plain = true }))
  end
  if params.history ~= nil then
    prompt.apply_history({ snapshot = params.history }, tab)
  end
  if params.catalog ~= nil then
    apply_catalog(params.catalog, params.tab)
  end
  if params.status ~= nil then
    on_status_update(params)
  end
  local quota = top_level_quota(params)
  if quota ~= nil or params.status == nil then
    store.dispatch({ type = 'tab_status', tab = tab, status = quota or {} })
  end
end

local function count_level(records, level)
  local total = 0
  for _, rec in ipairs(records or {}) do
    if tostring(rec.level or ''):lower() == level then
      total = total + 1
    end
  end
  return total
end

local function dispatch_log_stats(stats)
  if type(stats) ~= 'table' then
    return
  end
  local cur = store.get().log_stats
  local error_count = stats.error or stats.errors or stats.error_count
  local warn_count = stats.warn or stats.warnings or stats.warn_count
  store.dispatch({
    type = 'log_stats',
    error = type(error_count) == 'number' and error_count or cur.error,
    warn = type(warn_count) == 'number' and warn_count or cur.warn,
    total = type(stats.total) == 'number' and stats.total or cur.total,
    ring_len = type(stats.ring_len) == 'number' and stats.ring_len or cur.ring_len,
  })
end

local refresh_queue_popup

local function on_activity_update(params)
  params = params or {}
  local tab = resolve_tab(params.tab)
  store.dispatch({
    type = 'tab_activity',
    tab = tab,
    tool = params.tool,
    plan = params.plan,
    has_tool = params.tool ~= nil,
    has_plan = params.plan ~= nil,
  })
end

function on_status_update(params)
  params = params or {}
  if type(params.tabs) == 'table' then
    for id, value in pairs(params.tabs) do
      if type(value) == 'table' then
        local t = resolve_tab(id)
        store.dispatch({
          type = 'tab_status',
          tab = t,
          status = value,
        })
        if value.queued ~= nil or type(value.queued_items) == 'table' then
          local q = type(value.queued_items) == 'table' and #value.queued_items or tonumber(value.queued) or 0
          prompt.set_queue_count(t, q)
        end
      end
    end
  end

  local status = type(params.status) == 'table' and params.status or params
  local copy = {}
  for name, value in pairs(status) do
    if name ~= 'tabs' and name ~= 'status' and name ~= 'tab' then
      copy[name] = value
    end
  end
  local tab = resolve_tab(params.tab)
  store.dispatch({
    type = 'tab_status',
    tab = tab,
    status = copy,
  })
  if copy.queued ~= nil or type(copy.queued_items) == 'table' then
    local q = type(copy.queued_items) == 'table' and #copy.queued_items or tonumber(copy.queued) or 0
    prompt.set_queue_count(tab, q)
  end
  if refresh_queue_popup then
    refresh_queue_popup(tab)
  end

  local workers = status.workers
  if type(workers) == 'table' then
    last_workers = vim.deepcopy(workers)
    store.dispatch({ type = 'workers_count', count = #workers })
  elseif type(workers) == 'number' then
    store.dispatch({ type = 'workers_count', count = workers })
  end
  if status.log then
    dispatch_log_stats(status.log)
  end
  if volt_dashboard.is_open() then
    volt_dashboard.update(dashboard_snapshot(current_tab()))
  end
end

local function picker_value(item)
  if type(item) == 'table' then
    return item.value or item.id or item.label or item.name
  end
  return item
end

local open_backend_picker

local function refresh_accounts(backend, cb)
  rpc.accounts_usage(backend, function(err, result)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
      return
    end
    cb(result)
  end)
end

local function on_ui_intent(params)
  params = safe.tbl(params)
  local tab = resolve_tab(params.tab)
  local id = params.intent_id or params.picker_id or params.pick_id or params.id
    or ('i' .. tostring(tab_id(tab)))
  local items = params.items or params.choices or params.options or {}
  local is_model = (params.command or params.kind) == 'model'
  local groups = type(params.groups) == 'table' and params.groups or nil
  local function result(payload)
    payload.picker_id = id
    if is_model and type(id) == 'number' then
      payload.id = id
    end
    if params.request_id ~= nil then
      payload.request_id = params.request_id
    end
    if params.intent ~= nil then
      payload.intent = params.intent
    end
    rpc.ui_pick_result(tab_id(tab), payload)
  end
  local handle = picker.open({
    title = params.title or params.kind or params.intent or 'select',
    items = items,
    page_size = params.page_size,
    backend = params.backend,
    backends = (current_catalog() or {}).backends,
    current = params.current,
    current_reasoning = params.current_reasoning,
    reasoning_levels = params.reasoning_levels,
    on_switch_backend = is_model and function()
      open_backend_picker()
    end or nil,
    groups = groups,
    on_refresh_accounts = groups and refresh_accounts or nil,
    on_select = function(item, value, reasoning, meta)
      active_pickers[id] = nil
      meta = safe.tbl(meta)
      if meta.kind == 'account' then
        result({ kind = 'account', backend = meta.backend, account = meta.account })
        return
      end
      local selected = value ~= nil and value or picker_value(item)
      local payload = { selected = selected, value = value, item = item }
      if is_model then
        payload.kind = 'model'
        payload.backend = meta.backend
        payload.model = meta.model
        payload.reasoning = reasoning
        -- The bridge reads a missing account as "auto", so repeat the
        -- committed choice when the user did not change it.
        payload.account = meta.account or meta.current_account
      end
      result(payload)
    end,
    on_cancel = function()
      active_pickers[id] = nil
      result({ cancelled = true, kind = is_model and 'cancel' or nil })
    end,
  })
  active_pickers[id] = handle
end

local function on_ui_dismiss(params)
  params = params or {}
  local id = params.intent_id or params.picker_id or params.id
  if id == nil then
    return
  end
  local handle = active_pickers[id]
  active_pickers[id] = nil
  if handle then
    pcall(picker.close, handle, { cancelled = true })
  end
end

local function on_approval_requested(params)
  params = params or {}
  local id = params.approval_id or params.id
  if not id then
    return
  end
  params.approval_id = id
  if params.tab == nil then
    params.tab = tab_id(current_tab())
  end
  diff.open(params)
end

local function on_approval_resolved(params)
  params = params or {}
  local id = params.approval_id or params.id
  if id then
    diff.resolve(id)
  end
end

-- Structured panel payloads live in the tab's store entry as `panel_data[name]`,
-- so `dashboard_snapshot` (and volt_dashboard) can read them without a new reducer.
local function store_panel_data(tab, name, data)
  local info = store.tab(tab) or {}
  local panels = vim.deepcopy(type(info.panel_data) == 'table' and info.panel_data or {})
  panels[name] = data
  store.dispatch({ type = 'tab_status', tab = tab, status = { panel_data = panels } })
end

function on_panel_update(params)
  params = params or {}
  local name = params.panel or params.name
  if name == 'chat' then
    on_view_patch(params)
    return
  end
  local tab = resolve_tab(params.tab)
  if name and params.data ~= nil then
    store_panel_data(tab, name, params.data)
    -- The dashboard shows the current tab only; other tabs keep their data in the store.
    if type(params.data) == 'table' and tab == current_tab() and volt_dashboard and volt_dashboard.set_panel then
      volt_dashboard.set_panel(name, params.data)
    end
  end
  if not name or not vim.tbl_contains(sidebar.PANELS, name) then
    return
  end
  local lines = params.lines or params.text
  if type(lines) == 'string' then
    lines = vim.split(lines, '\n', { plain = true })
  end
  if type(lines) == 'table' then
    sidebar.set_lines(name, lines, tab)
  end
end

local log_subscribed = false

local function ensure_log_subscribed(tab)
  if not rpc.is_running() then
    log_subscribed = false
    return
  end
  if log_subscribed then
    return
  end
  log_subscribed = true
  rpc.log_subscribe(tab_id(tab), { min_level = 'info' }, function(err)
    if err then
      log_subscribed = false
      logger.warn('init', 'log/subscribe failed: ' .. tostring(err.message or err.code or err))
    end
  end)
end

local function on_log_snapshot(params)
  params = params or {}
  debug.on_snapshot(params, resolve_tab(params.tab))
  dispatch_log_stats(params.stats)
end

local function on_log_append(params)
  params = params or {}
  debug.on_append(params, resolve_tab(params.tab))
  if params.stats then
    dispatch_log_stats(params.stats)
  else
    local cur = store.get().log_stats
    local err_add = count_level(params.records, 'error')
    local warn_add = count_level(params.records, 'warn')
    if err_add > 0 or warn_add > 0 then
      store.dispatch({
        type = 'log_stats',
        error = cur.error + err_add,
        warn = cur.warn + warn_add,
        total = cur.total + #(params.records or {}),
        ring_len = cur.ring_len,
      })
    end
  end
end

local function on_log_dropped(params)
  debug.on_dropped(params, resolve_tab((params or {}).tab))
end

local function on_log_stats(params)
  params = params or {}
  dispatch_log_stats(params.stats or params)
  if volt_dashboard.is_open() then
    volt_dashboard.update(dashboard_snapshot(current_tab()))
  end
end

local function on_notify(params)
  params = params or {}
  local levels = { info = vim.log.levels.INFO, warn = vim.log.levels.WARN, error = vim.log.levels.ERROR }
  notify(params.message or params.msg or '', levels[params.level] or vim.log.levels.INFO)
end

local function quit_ui(params)
  float_term.close_and_kill()
  store.stop()
  rpc.stop()
  if _G.mini_harness and type(_G.mini_harness.on_quit) == 'function' then
    _G.mini_harness.on_quit(params)
    return
  end
  if vim.env.MINI_HARNESS_NO_QUIT == '1' then
    return
  end
  vim.schedule(function()
    pcall(vim.cmd, 'qa!')
  end)
end

local token_secret_win

local function close_token_secret()
  if token_secret_win and vim.api.nvim_win_is_valid(token_secret_win) then
    pcall(vim.api.nvim_win_close, token_secret_win, true)
  end
  token_secret_win = nil
end

-- Ephemeral one-time float for newly created/renewed token secrets.
-- Plaintext secrets are NEVER logged or persisted to swap/undo/shada.
local function show_created_token(params)
  params = params or {}
  local secret = params.secret
  if type(secret) ~= 'string' or secret == '' then
    return
  end
  close_token_secret()
  local lines = {
    'New admin/fleet token created (shown ONCE, never logged):',
    '',
    '  ID:     ' .. tostring(params.id or ''),
    '  Name:   ' .. tostring(params.name or ''),
    '  Role:   ' .. tostring(params.role or ''),
    '  Secret: ' .. secret,
    '',
    '  Copy now — press q or <Esc> to wipe this buffer.',
  }
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undofile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  vim.bo[buf].readonly = true
  local width = math.max(50, math.min(vim.o.columns - 4, math.max(64, #secret + 14)))
  local height = math.min(#lines, math.max(6, vim.o.lines - 6))
  token_secret_win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' Token Secret (One-Time) ',
    title_pos = 'center',
    width = width,
    height = height,
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(1, math.floor((vim.o.columns - width) / 2) - 1),
    zindex = 70,
  })
  for _, lhs in ipairs({ 'q', '<Esc>' }) do
    vim.keymap.set('n', lhs, close_token_secret, { buffer = buf, silent = true, nowait = true })
  end
end

-- One-time float for a claimed provision command, which embeds a secret.
-- It is NEVER logged, sent to the chat view or persisted to swap/undo/shada.
-- An open claim is not replaced by a later one: neither can be fetched again.
local function show_provision_claim(params)
  params = params or {}
  local secret = params.command
  if type(secret) ~= 'string' or secret == '' then
    return
  end
  local lines = {
    'Provision command claimed (shown ONCE, never logged):',
    '',
    '  ID:      ' .. tostring(params.id or ''),
    '  Expires: ' .. tostring(params.expires_at or ''),
    '',
  }
  vim.list_extend(lines, vim.split(secret, '\n', { plain = true }))
  vim.list_extend(lines, { '', '  y copies the command · q or <Esc> wipes this buffer.' })
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undofile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  vim.bo[buf].readonly = true
  local width = math.max(50, math.min(vim.o.columns - 4, 100))
  local rows = 0
  for _, line in ipairs(lines) do
    rows = rows + math.max(1, math.ceil(vim.fn.strdisplaywidth(line) / width))
  end
  local height = math.min(rows, math.max(6, vim.o.lines - 6))
  local win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' Provision Command (One-Time) ',
    title_pos = 'center',
    width = width,
    height = height,
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(1, math.floor((vim.o.columns - width) / 2) - 1),
    zindex = 70,
  })
  vim.wo[win].wrap = true
  local opts = { buffer = buf, silent = true, nowait = true }
  vim.keymap.set('n', 'y', function()
    if pcall(vim.fn.setreg, '+', secret) then
      notify('provision command copied to the + register')
    else
      notify('cannot write the + register', vim.log.levels.ERROR)
    end
  end, opts)
  for _, lhs in ipairs({ 'q', '<Esc>' }) do
    vim.keymap.set('n', lhs, function()
      pcall(vim.api.nvim_win_close, win, true)
    end, opts)
  end
end

-- Design loop ----------------------------------------------------------------

-- `asks` holds the open question of each running design, keyed by design id.
local design_ui = { asks = {} }

function design_ui.close(id)
  local entry = design_ui.asks[id]
  if entry and entry.picker then
    pcall(picker.close, entry.picker, { cancelled = true })
    entry.picker = nil
  end
end

function design_ui.reply(ask, payload)
  payload.id = ask.id
  if not payload.cancel then
    payload.ask_id = ask.ask_id
  end
  rpc.design_reply(payload, function(err)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
      return
    end
    local entry = design_ui.asks[ask.id]
    if entry and entry.ask.ask_id == ask.ask_id then
      design_ui.asks[ask.id] = nil
    end
  end)
end

-- Dismissing the picker leaves the question open; `:MhDesign` shows it again.
function design_ui.open(id)
  local entry = design_ui.asks[id]
  if not entry then
    return
  end
  design_ui.close(id)
  local ask = entry.ask
  local question = tostring(ask.question or '')
  local items = {}
  for index, option in ipairs(ask.options or {}) do
    -- The bridge counts options from zero.
    items[#items + 1] = { label = tostring(option), choice = index - 1, preview = question }
  end
  items[#items + 1] = { label = 'Type an answer…', free_text = true, preview = question }
  items[#items + 1] = { label = 'Cancel this design', cancel = true, preview = question }
  entry.picker = picker.open({
    title = 'design ' .. tostring(id),
    items = items,
    on_select = function(item)
      entry.picker = nil
      if item.cancel then
        design_ui.reply(ask, { cancel = true })
      elseif item.free_text then
        vim.schedule(function()
          vim.ui.input({ prompt = question .. ' ' }, function(text)
            if text and vim.trim(text) ~= '' then
              design_ui.reply(ask, { text = text })
            end
          end)
        end)
      else
        design_ui.reply(ask, { choice = item.choice })
      end
    end,
    on_cancel = function()
      entry.picker = nil
      notify('design question left open; run :MhDesign to answer it')
    end,
  })
end

function design_ui.on_ask(params)
  params = params or {}
  if params.id == nil or params.ask_id == nil then
    return
  end
  -- The bridge resends open questions whenever it rebuilds the view.
  local entry = design_ui.asks[params.id]
  if entry and entry.ask.ask_id == params.ask_id and entry.picker and not entry.picker.closed then
    return
  end
  design_ui.close(params.id)
  design_ui.asks[params.id] = { ask = params }
  design_ui.open(params.id)
end

function design_ui.on_done(params)
  local id = (params or {}).id
  if id ~= nil then
    design_ui.close(id)
    design_ui.asks[id] = nil
  end
end

function design_ui.start(line)
  rpc.design_start(tab_id(current_tab()), { line = line }, function(err)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
    end
  end)
end

-- `:MhDesign [--flags] <brief>`; bare, it reopens this tab's question or asks for a brief.
function design_ui.command(args)
  local line = vim.trim(args or '')
  if line ~= '' then
    design_ui.start(line)
    return
  end
  local tab = tab_id(current_tab())
  for id, entry in pairs(design_ui.asks) do
    if entry.ask.tab == tab then
      design_ui.open(id)
      return
    end
  end
  vim.ui.input({ prompt = 'Design brief: ' }, function(text)
    if text and vim.trim(text) ~= '' then
      design_ui.start(vim.trim(text))
    end
  end)
end

local handlers = {
  ['view/patch'] = on_view_patch,
  ['view/snapshot'] = on_view_snapshot,
  ['status/update'] = on_status_update,
  ['activity/update'] = on_activity_update,
  ['history/snapshot'] = function(params)
    prompt.apply_history(params or {}, resolve_tab((params or {}).tab))
  end,
  ['history/append'] = function(params)
    params = params or {}
    prompt.apply_history({
      entry = params.entry or params.text or params.value,
    }, resolve_tab(params.tab))
  end,
  ['catalog/update'] = function(params)
    apply_catalog(params, (params or {}).tab)
  end,
  ['ui/intent'] = on_ui_intent,
  ['ui/dismiss'] = on_ui_dismiss,
  ['ui/quit'] = quit_ui,
  ['approval/requested'] = on_approval_requested,
  ['approval/resolved'] = on_approval_resolved,
  ['panel/update'] = on_panel_update,
  ['log/snapshot'] = on_log_snapshot,
  ['log/append'] = on_log_append,
  ['log/dropped'] = on_log_dropped,
  ['log/stats'] = on_log_stats,
  ['cast/opened'] = function(params)
    params = params or {}
    if params.id == nil then
      return
    end
    cast.open({
      id = params.id,
      width = params.width,
      height = params.height,
      duration = params.duration,
      title = params.title,
    })
  end,
  ['cast/frame'] = function(params)
    cast.on_frame(params or {})
  end,
  ['cast/hud'] = function(params)
    cast.on_hud(params or {})
  end,
  ['shell/opened'] = function(params)
    params = params or {}
    local page = resolve_tab(params.tab)
    if page ~= current_tab() then
      vim.api.nvim_set_current_tabpage(page)
    end
    shell.open({ id = params.id }, page)
  end,
  ['shell/output'] = function(params)
    params = params or {}
    shell.on_output(params, shell.state(resolve_tab(params.tab)))
  end,
  ['shell/exit'] = function(params)
    params = params or {}
    shell.on_exit(params, shell.state(resolve_tab(params.tab)))
  end,
  ['notify'] = on_notify,
  ['admin/token_created'] = show_created_token,
  ['admin/provision_claimed'] = show_provision_claim,
  ['design/ask'] = design_ui.on_ask,
  ['design/done'] = design_ui.on_done,
  -- Legacy notifications keep working while the bridge is migrated.
  ['view/toast'] = on_notify,
  ['view/open_diff'] = on_approval_requested,
}

-- Wiring --------------------------------------------------------------------

chat.setup({ on_focus_prompt = logger.wrap('chat keymap', write_in_prompt) })
sidebar.setup({ on_dismiss = logger.wrap('sidebar keymap', focus_prompt_window) })

prompt.setup({
  on_submit = logger.wrap('prompt submit', function(tab, text)
    local id = tab_id(tab)
    local is_slash = vim.trim(text):sub(1, 1) == '/'
    if not is_slash then
      store.dispatch({ type = 'tab_optimistic_busy', tab = tab })
    end
    rpc.repl_submit(id, text, function(err)
      if err then
        if not is_slash then
          store.dispatch({ type = 'tab_status', tab = tab, status = { busy = false } })
        end
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      end
    end)
  end),
  on_submit_now = logger.wrap('prompt submit_now', function(tab, text)
    local id = tab_id(tab)
    local is_slash = vim.trim(text):sub(1, 1) == '/'
    if not is_slash then
      store.dispatch({ type = 'tab_optimistic_busy', tab = tab })
    end
    rpc.repl_submit_now(id, text, function(err)
      if err then
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      end
    end)
  end),
  on_steer = logger.wrap('prompt steer', function(tab, text)
    local id = tab_id(tab)
    local is_slash = vim.trim(text):sub(1, 1) == '/'
    if not is_slash then
      store.dispatch({ type = 'tab_optimistic_busy', tab = tab })
    end
    rpc.repl_steer(id, text, function(err)
      if err then
        if not is_slash then
          store.dispatch({ type = 'tab_status', tab = tab, status = { busy = false } })
        end
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      end
    end)
  end),
})

diff.setup({
  action = rpc.action,
  decide = function(payload, cb)
    local tab = payload.tab
    if tab == nil then
      tab = tab_id(current_tab())
    end
    rpc.approval_decide(tab, payload, cb)
  end,
})

debug.setup({
  request = function(method, params, cb)
    rpc.request(method, params, cb)
  end,
  on_resync = function(tab)
    rpc.log_resync(tab_id(tab))
  end,
  on_close = function(tab)
    if sidebar.visible(tab) and sidebar.current_panel(tab) == 'debug' then
      sidebar.close(tab)
      focus_prompt_window()
      return true
    end
  end,
})

sidebar.set_panel('debug', {
  get_buf = function(tab)
    return debug.get(tab)
  end,
  on_open = function(tab)
    ensure_log_subscribed(tab)
    local st = debug.state(tab)
    if st and st.follow then
      debug.follow_bottom(st)
    end
  end,
})

local function confirm_action(prompt_text, fn)
  local hook = _G.mini_harness and _G.mini_harness.confirm
  if type(hook) == 'function' then
    if hook(prompt_text) then
      fn()
    end
    return
  end
  local ok_c, choice = pcall(vim.fn.confirm, prompt_text, '&No\n&Yes', 1)
  if ok_c and choice == 2 then
    fn()
  end
end

local function panel_line_at_cursor(buf)
  local win = vim.fn.bufwinid(buf)
  if win == -1 then
    return nil
  end
  local row = vim.api.nvim_win_get_cursor(win)[1]
  local line = vim.api.nvim_buf_get_lines(buf, row - 1, row, false)[1] or ''
  if line == '' or line:sub(1, 1) == '#' then
    return nil
  end
  return line
end

local function first_token(line)
  if not line then
    return nil
  end
  return line:match('^%s*(%S+)')
end

local function run_worker_control(worker_id, action)
  if not worker_id or worker_id == '' then
    return
  end
  local send = function()
    rpc.admin_worker_control(tab_id(current_tab()), { worker_id = worker_id, action = action })
  end
  if action == 'reject' or action == 'restart' or action == 'shutdown' or action == 'update' then
    confirm_action(('Confirm %s on worker %s?'):format(action, worker_id), send)
  else
    send()
  end
end

local function refresh_panel_if_running(panel, tab)
  if rpc.is_running() then
    rpc.panel_action(tab_id(tab), { panel = panel })
  end
end

sidebar.set_panel('workers', {
  on_open = function(tab)
    refresh_panel_if_running('workers', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    local function selected_worker()
      return first_token(panel_line_at_cursor(buf))
    end
    vim.keymap.set('n', 'r', logger.wrap('workers refresh', function()
      rpc.panel_action(tab_id(tab), { panel = 'workers' })
    end), opts)
    for lhs, action in pairs({
      a = 'approve',
      x = 'reject',
      R = 'restart',
      S = 'shutdown',
      U = 'update',
    }) do
      vim.keymap.set('n', lhs, logger.wrap('workers ' .. action, function()
        local wid = selected_worker()
        if wid then
          run_worker_control(wid, action)
        end
      end), opts)
    end
    for _, lhs in ipairs({ 't', '<CR>' }) do
      vim.keymap.set('n', lhs, logger.wrap('workers shell', function()
        local wid = selected_worker()
        if wid then
          rpc.action('open_shell', { worker_id = wid })
        end
      end), opts)
    end
  end,
})

sidebar.set_panel('approvals', {
  on_open = function(tab)
    refresh_panel_if_running('approvals', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    local function decide_line(allow)
      local line = panel_line_at_cursor(buf)
      if not line then
        return
      end
      local srv_id = line:match('^%[server%]%s+(%S+)')
      if srv_id then
        rpc.admin_approval_decide(tab_id(tab), { approval_id = srv_id, allow = allow })
        return
      end
      local local_id = first_token(line)
      if local_id then
        rpc.approval_decide(tab_id(tab), {
          id = local_id,
          decision = allow and 'AllowOnce' or 'Deny',
        })
      end
    end
    vim.keymap.set('n', 'y', logger.wrap('approvals allow', function()
      decide_line(true)
    end), opts)
    vim.keymap.set('n', 'n', logger.wrap('approvals deny', function()
      decide_line(false)
    end), opts)
    vim.keymap.set('n', 'r', logger.wrap('approvals refresh', function()
      rpc.panel_action(tab_id(tab), { panel = 'approvals' })
    end), opts)
  end,
})

sidebar.set_panel('recordings', {
  on_open = function(tab)
    refresh_panel_if_running('recordings', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    vim.keymap.set('n', '<CR>', logger.wrap('recordings open', function()
      local line = panel_line_at_cursor(buf)
      if not line then
        return
      end
      local srv_id = line:match('^%[server%]%s+(%S+)')
      if srv_id then
        rpc.admin_recording_open(tab_id(tab), { id = srv_id })
        return
      end
      local name = first_token(line)
      if name then
        rpc.cast_open(tab_id(tab), { path = name })
      end
    end), opts)
    vim.keymap.set('n', 'r', logger.wrap('recordings refresh', function()
      rpc.panel_action(tab_id(tab), { panel = 'recordings' })
    end), opts)
  end,
})

sidebar.set_panel('tokens', {
  on_open = function(tab)
    refresh_panel_if_running('tokens', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    local function selected_token()
      return first_token(panel_line_at_cursor(buf))
    end
    vim.keymap.set('n', 'r', logger.wrap('tokens refresh', function()
      rpc.admin_tokens_list(tab_id(tab))
    end), opts)
    vim.keymap.set('n', 'c', logger.wrap('tokens create', function()
      local name = vim.trim(vim.fn.input('Token name: '))
      if name == '' then
        return
      end
      local role = vim.trim(vim.fn.input('Role (ctl/worker/admin) [ctl]: '))
      if role == '' then
        role = 'ctl'
      end
      rpc.admin_token_create(tab_id(tab), { name = name, role = role })
    end), opts)
    vim.keymap.set('n', 'f', logger.wrap('tokens freeze', function()
      local id = selected_token()
      if id then
        rpc.admin_token_action(tab_id(tab), { id = id, action = 'freeze' })
      end
    end), opts)
    vim.keymap.set('n', 'u', logger.wrap('tokens unfreeze', function()
      local id = selected_token()
      if id then
        rpc.admin_token_action(tab_id(tab), { id = id, action = 'unfreeze' })
      end
    end), opts)
    vim.keymap.set('n', 'x', logger.wrap('tokens revoke', function()
      local id = selected_token()
      if id then
        confirm_action(('Revoke token %s?'):format(id), function()
          rpc.admin_token_action(tab_id(tab), { id = id, action = 'revoke' })
        end)
      end
    end), opts)
    vim.keymap.set('n', 'R', logger.wrap('tokens renew', function()
      local id = selected_token()
      if id then
        confirm_action(('Renew/rotate token %s?'):format(id), function()
          rpc.admin_token_action(tab_id(tab), { id = id, action = 'renew' })
        end)
      end
    end), opts)
  end,
})

sidebar.set_panel('connections', {
  on_open = function(tab)
    refresh_panel_if_running('connections', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    vim.keymap.set('n', 'r', logger.wrap('connections refresh', function()
      rpc.admin_connections_list(tab_id(tab))
    end), opts)
    vim.keymap.set('n', 'd', logger.wrap('connections disconnect', function()
      local id = tonumber(first_token(panel_line_at_cursor(buf)))
      if id then
        confirm_action(('Disconnect connection %d?'):format(id), function()
          rpc.admin_connection_disconnect(tab_id(tab), { conn_id = id })
        end)
      end
    end), opts)
  end,
})

sidebar.set_panel('audit', {
  on_open = function(tab)
    refresh_panel_if_running('audit', tab)
  end,
  on_create = function(buf, tab)
    local opts = { buffer = buf, silent = true, nowait = true }
    vim.keymap.set('n', 'r', logger.wrap('audit refresh', function()
      rpc.admin_audit_query(tab_id(tab), { limit = 100 })
    end), opts)
  end,
})

shell.setup({
  request = function(method, params, cb)
    rpc.request(method, params, cb)
  end,
})

cast.setup({
  on_action = logger.wrap('cast keymap', function(name, value)
    rpc.cast_ctl(tab_id(current_tab()), { action = name, value = value })
  end),
  on_close = logger.wrap('cast close', function(id)
    rpc.cast_close(tab_id(current_tab()), { id = id })
  end),
})

health.setup()

-- Keymaps -------------------------------------------------------------------

local function map(lhs, fn, desc)
  vim.keymap.set('n', lhs, logger.wrap('keymap ' .. lhs, fn), { desc = desc, silent = true })
end

local function command(name, fn, desc)
  local run = logger.wrap('command :' .. name, fn)
  pcall(vim.api.nvim_create_user_command, name, function()
    run()
  end, { desc = desc })
end

pcall(vim.api.nvim_create_user_command, 'MhDesign', logger.wrap('command :MhDesign', function(opts)
  design_ui.command(opts.args)
end), { nargs = '*', desc = 'mini-harness: start a design or answer its question' })

pcall(vim.api.nvim_create_user_command, 'MhSteer', logger.wrap('command :MhSteer', function(opts)
  local text = vim.trim((opts and opts.args) or '')
  if text == '' then
    notify('usage: :MhSteer <text>', vim.log.levels.WARN)
    return
  end
  local tab = current_tab()
  store.dispatch({ type = 'tab_optimistic_busy', tab = tab })
  rpc.repl_steer(tab_id(tab), text, function(err)
    if err then
      store.dispatch({ type = 'tab_status', tab = tab, status = { busy = false } })
      notify(err.message or tostring(err), vim.log.levels.ERROR)
    end
  end)
end), { nargs = '*', desc = 'mini-harness: steer the running turn immediately' })

local function toggle_sidebar()
  local tab = current_tab()
  if sidebar.visible(tab) then
    sidebar.close(tab)
    focus_prompt_window()
  else
    sidebar.open(sidebar.current_panel(tab) or 'workers', tab)
  end
end

-- Open (and focus) one panel; asking for the panel already shown closes it.
local function toggle_panel(name)
  local tab = current_tab()
  if sidebar.visible(tab) and sidebar.current_panel(tab) == name then
    sidebar.close(tab)
    focus_prompt_window()
    return
  end
  local win = sidebar.open(name, tab)
  if win and vim.api.nvim_win_is_valid(win) then
    vim.api.nvim_set_current_win(win)
  end
end

local function new_tab()
  vim.cmd('tabnew')
  local tab = current_tab()
  remember_tab(tab, vim.api.nvim_tabpage_get_number(tab))
  ensure_layout(tab)
  rpc.tab_open({ tab = tab_id(tab) }, function(err, result)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
      return
    end
    result = result or {}
    local id = result.tab or result.tab_id
    if id ~= nil then
      remember_tab(tab, id)
    end
    apply_workspace_root(result.workspace_root)
  end)
  if vim.env.MINI_HARNESS_NO_AUTOSTART ~= '1' then
    pcall(vim.cmd, 'startinsert')
  end
end

local function cancel_turn()
  rpc.repl_cancel(tab_id(current_tab()), {})
end

local function submit_slash(cmd)
  rpc.repl_submit(tab_id(current_tab()), cmd, function(err)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
    end
  end)
end

local function open_model_picker()
  submit_slash('/model')
end

local function open_mode_picker()
  submit_slash('/mode')
end

open_backend_picker = function()
  submit_slash('/backend')
end

local function refresh()
  local tab = tab_id(current_tab())
  rpc.view_resync(tab, {})
  rpc.log_resync(tab, {})
end

-- Defined further down; the dashboard menu reaches both.
local open_sessions, open_palette

local function open_dashboard(initial_tab)
  if volt_dashboard.is_open() then
    volt_dashboard.close()
    focus_prompt_window()
    return
  end
  local function close_then(fn)
    volt_dashboard.close()
    fn()
  end
  volt_dashboard.open({
    tab = initial_tab,
    snapshot = dashboard_snapshot(current_tab()),
    -- Admin RPCs (`admin/*`) go to the bridge as-is; params may carry secrets and are never logged here.
    on_admin = function(method, params)
      rpc.request(method, params)
    end,
    on_model = function()
      close_then(open_model_picker)
    end,
    on_mode = function()
      close_then(open_mode_picker)
    end,
    on_sessions = function()
      close_then(open_sessions)
    end,
    on_palette = function()
      close_then(open_palette)
    end,
    on_settings_get = function(cb)
      rpc.settings_get(cb)
    end,
    on_settings_update = function(params, cb)
      rpc.settings_update(params, cb)
    end,
    on_debug = function()
      close_then(function()
        vim.cmd('MhDebug')
      end)
    end,
    on_toggle = function(key, val)
      if key == 'thoughts' then
        submit_slash('/settings thoughts ' .. (val and 'on' or 'off'))
      elseif key == 'rtk' then
        submit_slash('/settings rtk ' .. (val and 'on' or 'off'))
      elseif key == 'compact_native' then
        submit_slash('/settings compact native ' .. (val and 'on' or 'off'))
      end
    end,
    on_mode_set = function(mode)
      submit_slash('/mode ' .. mode)
    end,
    on_refresh_workers = function()
      rpc.panel_action(tab_id(current_tab()), { panel = 'workers' })
      refresh()
    end,
    on_worker_shell = function(id)
      rpc.action('open_shell', { worker_id = id })
    end,
    on_worker_control = function(id, action)
      run_worker_control(id, action)
    end,
  })
end

local function toggle_terminal()
  -- A remote or stale root is not a usable local cwd.
  local cwd = workspace_root
  if cwd and vim.fn.isdirectory(cwd) ~= 1 then
    cwd = nil
  end
  float_term.toggle({ cwd = cwd })
end

function open_palette()
  palette.open({
    catalog = current_catalog(),
    on_execute = logger.wrap('palette execute', submit_slash),
    on_edit = function(line)
      -- Deferred: the palette's pending stopinsert must run first.
      vim.schedule(logger.wrap('palette edit', function()
        local tab = current_tab()
        local buf = prompt.get(tab)
        write_in_prompt(tab, 'A')
        prompt.set_text(buf, line)
        prompt.resize(buf)
      end))
    end,
  })
end

local SESSION_PREVIEW_DELAY_MS = 120
local sessions_view
local sessions_request = 0

local function close_sessions_view(view)
  if view.timer then
    view.timer:stop()
    view.timer:close()
    view.timer = nil
  end
  if sessions_view == view then
    sessions_view = nil
  end
end

local function resume_session(id, in_new_tab)
  rpc.sessions_resume(tab_id(current_tab()), id, in_new_tab, logger.wrap('sessions resume', function(err, result)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
      return
    end
    result = result or {}
    if not in_new_tab or result.tab == nil then
      return
    end
    -- The response precedes the new tab's notifications, so map the id now.
    vim.cmd('tabnew')
    local tab = current_tab()
    remember_tab(tab, result.tab)
    ensure_layout(tab)
    apply_workspace_root(result.workspace_root)
    rpc.tab_focus(result.tab, {})
  end))
end

local function session_item(session)
  local label = session.label or session.first_prompt or session.id
  if session.locked and not vim.startswith(label, '🔒') then
    label = '🔒 ' .. label
  end
  local detail = session.detail
    or ('%s/%s · %s messages'):format(
      session.backend or '?',
      session.model or 'default',
      tostring(session.message_count or 0)
    )
  return { id = session.id, label = label, detail = detail }
end

-- Fetch the highlighted session's preview once the selection settles.
local function session_preview(view, item)
  local id = item.id
  if view.cache[id] then
    return view.cache[id]
  end
  local loading = item.label .. '\n\nLoading preview…'
  if view.wanted == id or view.inflight[id] then
    return loading
  end
  view.wanted = id
  view.timer = view.timer or (vim.uv or vim.loop).new_timer()
  view.timer:stop()
  view.timer:start(SESSION_PREVIEW_DELAY_MS, 0, vim.schedule_wrap(logger.wrap('sessions preview', function()
    local handle = view.handle
    if not handle or handle.closed or view.wanted ~= id then
      return
    end
    view.wanted = nil
    local entry = handle.full[handle.index]
    if not entry or entry.item.id ~= id then
      return
    end
    view.inflight[id] = true
    rpc.sessions_preview(id, function(err, result)
      view.inflight[id] = nil
      if err then
        view.cache[id] = 'preview unavailable: ' .. tostring(err.message or err)
      else
        view.cache[id] = table.concat((result or {}).lines or {}, '\n')
      end
      if not handle.closed then
        picker.refresh_preview(handle)
      end
    end)
  end)))
  return loading
end

local function show_sessions(sessions)
  if sessions_view then
    picker.close(sessions_view.handle)
    close_sessions_view(sessions_view)
  end
  local view = { cache = {}, inflight = {} }
  view.handle = picker.open({
    title = 'sessions — <CR> resume · <C-t> new tab',
    items = vim.tbl_map(session_item, sessions),
    preview = function(item)
      return session_preview(view, item)
    end,
    on_select = function(item)
      close_sessions_view(view)
      resume_session(item.id, false)
    end,
    on_cancel = function()
      close_sessions_view(view)
    end,
  })
  sessions_view = view
  vim.keymap.set('n', '<C-t>', logger.wrap('sessions new tab', function()
    local handle = view.handle
    local entry = not handle.closed and handle.full[handle.index]
    if not entry then
      return
    end
    picker.close(handle)
    close_sessions_view(view)
    -- Let the picker restore its origin window before a new tab is opened.
    vim.schedule(function()
      resume_session(entry.item.id, true)
    end)
  end), { buffer = view.handle.list_buf, silent = true, nowait = true, desc = 'resume in new tab' })
end

function open_sessions()
  sessions_request = sessions_request + 1
  local serial = sessions_request
  rpc.sessions_list(tab_id(current_tab()), { limit = 100 }, logger.wrap('sessions list', function(err, result)
    if serial ~= sessions_request then
      return
    end
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
      return
    end
    local sessions = (result or {}).sessions or {}
    if #sessions == 0 then
      notify('no saved sessions found')
      return
    end
    show_sessions(sessions)
  end))
end

local HELP_LINES = {
  'mini-harness keymaps',
  '',
  '  <Space>m  :MhModel       switch model (/model)',
  '  <Space>d  :MhDashboard   dashboard & settings (toggle)',
  '  <Space>M  :MhMode        switch permission mode (/mode)',
  '  <Space>B  :MhBackend     switch backend (/backend)',
  '  <Space>n  :MhNewTab      new tab',
  '  <Space>t  :MhTerm        floating terminal (hide keeps it running)',
  '  <Space>c  :MhPalette     command palette (<C-e> edit in prompt)',
  '  <Space>h  :MhSessions    saved sessions (<CR> resume, <C-t> new tab)',
  '  <Space>q  :MhQueue       queued prompts (<CR>/s send now, d drop, C clear)',
  '  <CR> / <M-CR> / <C-s>    queue prompt (Normal: <CR>, Insert: <M-CR>/<C-s>)',
  '  <C-CR> / :MhSteer <text> steer the running turn immediately',
  '  :MhQueueClear            clear queued prompts',
  '            :MhQuit / :qa  quit mini-harness UI (/exit, /quit, :MhExit)',
  '',
  '  <Space>1  :MhWorkers     workers panel (again to close)',
  '  <Space>2  :MhServers     servers panel',
  '  <Space>3  :MhApprovals   approvals panel',
  '  <Space>4  :MhRecordings  recordings panel',
  '  <Space>5  :MhDebug       debug panel',
  '  <Space>6  :MhSettings    settings panel',
  '  <Space>7  :MhTokens      admin tokens panel',
  '  <Space>8  :MhConnections admin connections panel',
  '  <Space>9  :MhAudit       admin audit panel (read-only)',
  '  <Space>?  :MhHelp        this help',
  '            :MhUiLog       Neovim UI log (read-only)',
  '            :MhClose       close the sidebar, menu, help or log',
  '  <Space>b     toggle sidebar',
  '  <Space>x     cancel current turn',
  '  <Space>r     refresh view and logs',
  '  gt / gT      next / previous tab',
  '',
  '  prompt: <CR> queue / <C-CR> steer, <M-CR>/<C-s> queue (Insert), <Tab> complete, <C-p>/<C-n> history',
  '  diff:   a allow once, s session, e edited, r deny, q close',
  '  chat:   i/a/o write in prompt, <CR>/za toggle fold, <CR>/gf/click open link',
  '  file:   e / :MhEditFile enable edit (with confirm), q close readonly tab',
  '  log:    1..5 level, T target, F follow, <CR> detail, C clear, E export',
  '  cast:   Space pause, arrows seek, <> speed, 0..9 percent, q quit',
  '',
  '  press q, <Esc> or <Space>? to close',
}

local help_win, help_buf

local function close_help()
  safe.close_win(help_win, true)
  help_win = nil
end

local function show_help()
  if help_win and vim.api.nvim_win_is_valid(help_win) then
    close_help()
    return
  end
  help_buf = vim.api.nvim_create_buf(false, true)
  vim.bo[help_buf].buftype = 'nofile'
  vim.bo[help_buf].bufhidden = 'wipe'
  vim.bo[help_buf].swapfile = false
  vim.api.nvim_buf_set_lines(help_buf, 0, -1, false, HELP_LINES)
  vim.bo[help_buf].modifiable = false
  local width = math.max(40, math.min(vim.o.columns - 4, 78))
  local height = math.min(#HELP_LINES, math.max(6, vim.o.lines - 6))
  help_win = vim.api.nvim_open_win(help_buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' mini-harness help ',
    title_pos = 'center',
    width = width,
    height = height,
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(1, math.floor((vim.o.columns - width) / 2) - 1),
  })
  for _, lhs in ipairs({ 'q', '<Esc>', '<Space>?' }) do
    vim.keymap.set('n', lhs, close_help, { buffer = help_buf, silent = true, nowait = true })
  end
end

local ui_log_win

local function close_ui_log()
  safe.close_win(ui_log_win, true)
  ui_log_win = nil
end

-- A copy of the log in a scratch float, so the file itself cannot be edited.
local function show_ui_log()
  if ui_log_win and vim.api.nvim_win_is_valid(ui_log_win) then
    close_ui_log()
    return
  end
  local path = logger.path()
  local lines = {}
  local file = path and io.open(path, 'r')
  if file then
    for line in file:lines() do
      lines[#lines + 1] = line
    end
    file:close()
  end
  if #lines == 0 then
    lines = { path and '(no log entries yet)' or '(no log file: set HOME or XDG_STATE_HOME)' }
  end
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  vim.bo[buf].readonly = true
  local width = math.max(20, math.floor(vim.o.columns * 0.8))
  local height = math.max(6, math.floor(vim.o.lines * 0.8))
  ui_log_win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' ' .. (path and vim.fn.fnamemodify(path, ':~') or 'UI log') .. ' ',
    title_pos = 'center',
    width = width,
    height = height,
    row = math.max(0, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(0, math.floor((vim.o.columns - width) / 2) - 1),
  })
  safe.set_cursor(ui_log_win, { #lines, 0 })
  for _, lhs in ipairs({ 'q', '<Esc>' }) do
    vim.keymap.set('n', lhs, close_ui_log, { buffer = buf, silent = true, nowait = true })
  end
end

local function close_active()
  for _, handle in pairs(active_pickers) do
    picker.cancel(handle)
  end
  close_help()
  close_ui_log()
  close_token_secret()
  sidebar.close(current_tab())
  focus_prompt_window()
end

local PANEL_COMMANDS = {
  workers = 'MhWorkers',
  servers = 'MhServers',
  approvals = 'MhApprovals',
  recordings = 'MhRecordings',
  debug = 'MhDebug',
  settings = 'MhSettings',
  tokens = 'MhTokens',
  connections = 'MhConnections',
  audit = 'MhAudit',
}

for index, name in ipairs(sidebar.PANELS) do
  local function toggle()
    toggle_panel(name)
  end
  map('<Space>' .. index, toggle, 'mini-harness ' .. name .. ' panel')
  command(PANEL_COMMANDS[name], toggle, 'toggle the ' .. name .. ' panel')
end
map('<Space>b', toggle_sidebar, 'toggle sidebar')
map('<Space>d', open_dashboard, 'mini-harness dashboard')
map('<Space>n', new_tab, 'new mini-harness tab')
map('<Space>m', open_model_picker, 'switch model')
map('<Space>M', open_mode_picker, 'switch permission mode')
map('<Space>B', open_backend_picker, 'switch backend')
map('<Space>x', cancel_turn, 'cancel current turn')
map('<Space>r', refresh, 'refresh view and logs')
map('<Space>?', show_help, 'keymap help')
map('<Space>t', toggle_terminal, 'toggle floating terminal')
map('<Space>c', open_palette, 'command palette')
local queue_popup = nil

local function close_queue_popup()
  local pop = queue_popup
  queue_popup = nil
  if not pop then
    return
  end
  if pop.win and vim.api.nvim_win_is_valid(pop.win) then
    pcall(vim.api.nvim_win_close, pop.win, true)
  end
  if pop.buf and vim.api.nvim_buf_is_valid(pop.buf) then
    pcall(vim.api.nvim_buf_delete, pop.buf, { force = true })
  end
end

local function tab_queued_items(tab)
  local info = info_for(tab)
  local raw = info and info.queued_items or nil
  if type(raw) ~= 'table' then
    return {}
  end
  local out = {}
  for _, item in ipairs(raw) do
    if type(item) == 'table' and item.id ~= nil then
      out[#out + 1] = { id = item.id, text = tostring(item.text or '') }
    end
  end
  return out
end

local function render_queue_popup(pop)
  if not pop or not pop.buf or not vim.api.nvim_buf_is_valid(pop.buf) then
    return
  end
  local items = tab_queued_items(pop.tab)
  pop.items = items
  if #items == 0 then
    close_queue_popup()
    return
  end
  local lines = {}
  for i, item in ipairs(items) do
    lines[#lines + 1] = (' %d. %s'):format(i, item.text)
  end
  vim.bo[pop.buf].modifiable = true
  vim.api.nvim_buf_set_lines(pop.buf, 0, -1, false, lines)
  vim.bo[pop.buf].modifiable = false
  if pop.win and vim.api.nvim_win_is_valid(pop.win) then
    local cur = vim.api.nvim_win_get_cursor(pop.win)[1]
    if cur > #items then
      pcall(vim.api.nvim_win_set_cursor, pop.win, { #items, 0 })
    end
    local height = math.max(1, math.min(#items, math.max(1, vim.o.lines - 6)))
    pcall(vim.api.nvim_win_set_config, pop.win, {
      relative = 'editor',
      width = pop.width,
      height = height,
      row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
      col = math.max(0, math.floor((vim.o.columns - pop.width) / 2)),
      border = 'rounded',
      title = (' Queue (%d) '):format(#items),
      title_pos = 'center',
      footer = ' <CR>/s Şimdi Gönder · d Sil · C Temizle · q Kapat ',
      footer_pos = 'center',
    })
  end
end

refresh_queue_popup = function(tab)
  if queue_popup and queue_popup.tab == tab then
    render_queue_popup(queue_popup)
  end
end

local function open_queue(tab)
  tab = tab or current_tab()
  if queue_popup and queue_popup.win and vim.api.nvim_win_is_valid(queue_popup.win) then
    close_queue_popup()
    return false
  end
  local items = tab_queued_items(tab)
  if #items == 0 then
    notify('Queue is empty', vim.log.levels.INFO)
    return false
  end
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].filetype = 'mh_queue'
  local width = math.max(44, math.min(84, vim.o.columns - 6))
  local height = math.max(1, math.min(#items, math.max(1, vim.o.lines - 6)))
  local win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    width = width,
    height = height,
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(0, math.floor((vim.o.columns - width) / 2)),
    style = 'minimal',
    border = 'rounded',
    title = (' Queue (%d) '):format(#items),
    title_pos = 'center',
    footer = ' <CR>/s Şimdi Gönder · d Sil · C Temizle · q Kapat ',
    footer_pos = 'center',
  })
  vim.wo[win][0].cursorline = true
  vim.wo[win][0].wrap = false
  queue_popup = { tab = tab, buf = buf, win = win, width = width, items = items }
  render_queue_popup(queue_popup)

  local function selected_item()
    if not queue_popup or not vim.api.nvim_win_is_valid(queue_popup.win) then
      return nil
    end
    local row = vim.api.nvim_win_get_cursor(queue_popup.win)[1]
    return queue_popup.items and queue_popup.items[row] or nil
  end

  local function send_now()
    local item = selected_item()
    if not item then
      return
    end
    local tid = tab_id(tab)
    close_queue_popup()
    rpc.repl_queue_send_now(tid, item.id, function(err)
      if err then
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      end
    end)
  end

  local function drop_item()
    local item = selected_item()
    if not item then
      return
    end
    local tid = tab_id(tab)
    rpc.repl_queue_drop(tid, item.id, function(err)
      if err then
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      end
    end)
  end

  local function clear_items()
    local tid = tab_id(tab)
    close_queue_popup()
    rpc.repl_queue_clear(tid, {}, function(err)
      if err then
        notify(err.message or tostring(err), vim.log.levels.ERROR)
      else
        notify('Queue cleared', vim.log.levels.INFO)
      end
    end)
  end

  local function dismiss()
    close_queue_popup()
    focus_prompt_window()
  end

  for _, lhs in ipairs({ '<CR>', 's' }) do
    vim.keymap.set('n', lhs, logger.wrap('queue send_now', send_now), { buffer = buf, silent = true, nowait = true })
  end
  for _, lhs in ipairs({ 'd', 'x' }) do
    vim.keymap.set('n', lhs, logger.wrap('queue drop', drop_item), { buffer = buf, silent = true, nowait = true })
  end
  vim.keymap.set('n', 'C', logger.wrap('queue clear', clear_items), { buffer = buf, silent = true, nowait = true })
  for _, lhs in ipairs({ 'q', '<Esc>', '<Space>q' }) do
    vim.keymap.set('n', lhs, logger.wrap('queue close', dismiss), { buffer = buf, silent = true, nowait = true })
  end
  return true
end

local function clear_queue()
  local tab = current_tab()
  rpc.repl_queue_clear(tab_id(tab), {}, function(err)
    if err then
      notify(err.message or tostring(err), vim.log.levels.ERROR)
    else
      close_queue_popup()
      notify('Queue cleared', vim.log.levels.INFO)
    end
  end)
end

map('<Space>h', open_sessions, 'saved sessions')
map('<Space>q', open_queue, 'manage queued prompts')
map('gt', function()
  vim.cmd('tabnext')
end, 'next tab')
map('gT', function()
  vim.cmd('tabprevious')
end, 'previous tab')

vim.api.nvim_create_autocmd('TabEnter', {
  callback = logger.wrap('TabEnter', function()
    local tab = current_tab()
    store.dispatch({ type = 'tab_focus', tab = tab })
    if rpc.is_running() and layouts[tab] then
      rpc.tab_focus(tab_id(tab), {})
    end
  end),
  desc = 'mini-harness tab focus',
})

vim.api.nvim_create_autocmd('WinClosed', {
  callback = logger.wrap('WinClosed', function(ev)
    local closed_win = tonumber(ev and ev.match)
    if not closed_win then
      return
    end
    for t, st in pairs(layouts) do
      if st and st.chat == closed_win then
        if closing_pair[t] then
          return
        end
        local pwin = st.prompt
        layouts[t] = nil
        if pwin and pwin ~= closed_win and vim.api.nvim_win_is_valid(pwin) then
          closing_pair[t] = true
          vim.schedule(function()
            if vim.api.nvim_win_is_valid(pwin) and vim.api.nvim_tabpage_is_valid(t) then
              local wins = vim.api.nvim_tabpage_list_wins(t)
              if #wins > 1 or #vim.api.nvim_list_tabpages() > 1 then
                pcall(vim.api.nvim_win_close, pwin, true)
              end
            end
            closing_pair[t] = nil
          end)
        end
        return
      elseif st and st.prompt == closed_win then
        -- Closing prompt keeps the chat window open; i/a/I/A/o/O reopens prompt.
        st.prompt = nil
        return
      end
    end
  end),
  desc = 'mini-harness close prompt when chat closes',
})

vim.api.nvim_create_autocmd('TabClosed', {
  callback = logger.wrap('TabClosed', function()
    for tab in pairs(store.get().tabs) do
      if type(tab) == 'number' and not vim.api.nvim_tabpage_is_valid(tab) then
        store.dispatch({ type = 'tab_close', tab = tab })
      end
    end
  end),
  desc = 'mini-harness tab close cleanup',
})

vim.api.nvim_create_autocmd('VimLeavePre', {
  callback = function()
    float_term.close_and_kill()
    store.stop()
    rpc.stop()
  end,
})

command('MhHelp', show_help, 'mini-harness keymaps')
command('MhNewTab', new_tab, 'open a new mini-harness tab')
command('MhModel', open_model_picker, 'open the model picker')
command('MhMode', open_mode_picker, 'open the permission mode picker')
command('MhBackend', open_backend_picker, 'open the backend picker')
command('MhDashboard', open_dashboard, 'open the mini-harness dashboard')
command('MhTerm', toggle_terminal, 'toggle the floating terminal')
command('MhPalette', open_palette, 'open the command palette')
command('MhSessions', open_sessions, 'browse saved sessions')
command('MhQueue', open_queue, 'manage queued prompts (send now or drop)')
command('MhQueueClear', clear_queue, 'clear queued prompts')
command('MhUiLog', show_ui_log, 'show the Neovim UI log')
command('MhClose', close_active, 'close the sidebar, menu, help or log')
command('MhExit', quit_ui, 'quit the mini-harness UI')
command('MhQuit', quit_ui, 'quit the mini-harness UI')
-- Re-register so that its errors are logged like every other command.
command('MhHealth', health.check, 'mini-harness health check')
command('MhEditFile', function()
  file_link.enable_edit()
end, 'switch readonly file-link buffer to edit mode')

-- Start the bridge only outside headless tests. -----------------------------

local function start_bridge()
  if vim.env.MINI_HARNESS_NO_BRIDGE == '1' then
    return
  end
  local bin = vim.env.MINI_HARNESS_BIN
  if not bin or bin == '' then
    logger.error('init', 'MINI_HARNESS_BIN is not set')
    notify('MINI_HARNESS_BIN is not set; start the UI with mini_harness ui', vim.log.levels.ERROR)
    return
  end
  local ok, args = pcall(vim.json.decode, vim.env.MINI_HARNESS_BRIDGE_ARGS or '[]')
  if not ok then
    logger.warn('init', 'MINI_HARNESS_BRIDGE_ARGS is not valid JSON; starting without arguments')
  end
  local initial = current_tab()
  log_subscribed = false
  rpc.start({
    bin = bin,
    args = ok and args or {},
    tab = tab_id(initial),
    handlers = handlers,
    on_ready = function(result)
      local id = result.tab or result.tab_id
      if id ~= nil then
        remember_tab(initial, id)
      end
      apply_workspace_root(result.workspace_root)
      ensure_log_subscribed(current_tab())
      if result.harness_bin then
        _G.mini_harness.harness_bin = result.harness_bin
      end
      if type(result.admin_enabled) == 'boolean' then
        bridge_admin_enabled = result.admin_enabled
        if volt_dashboard.is_open() then
          volt_dashboard.update(dashboard_snapshot(current_tab()))
        end
      end
    end,
  })
end

logger.session_start()

local initial_tab = current_tab()
remember_tab(initial_tab, vim.api.nvim_tabpage_get_number(initial_tab))
logger.wrap('startup layout', ensure_layout)(initial_tab)

_G.mini_harness = {
  chat = chat,
  prompt = prompt,
  picker = picker,
  sidebar = sidebar,
  debug = debug,
  cast = cast,
  shell = shell,
  diff = diff,
  file_link = file_link,
  rpc = rpc,
  logger = logger,
  health = health,
  store = store,
  dashboard = volt_dashboard,
  float_term = float_term,
  palette = palette,
  open_sessions = open_sessions,
  open_queue = open_queue,
  clear_queue = clear_queue,
  open_dashboard = open_dashboard,
  layout = ensure_layout,
  layouts = layouts,
  tab_id = tab_id,
  resolve_tab = resolve_tab,
  handlers = handlers,
  status = store.get(),
  help = show_help,
  new_tab = new_tab,
  quit = quit_ui,
  on_quit = nil,
  confirm = nil,
}

if vim.env.MINI_HARNESS_NO_AUTOSTART ~= '1' then
  vim.api.nvim_create_autocmd('VimEnter', {
    once = true,
    callback = logger.wrap('startup', function()
      local st = ensure_layout(current_tab())
      if st and valid_win(st.prompt, current_tab()) then
        vim.api.nvim_set_current_win(st.prompt)
        pcall(vim.cmd, 'startinsert')
      end
      start_bridge()
    end),
  })
end

return _G.mini_harness
