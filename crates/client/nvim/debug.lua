-- Live diagnostics buffer (mh_log) for the mini-harness Neovim UI.
--
-- The bridge forwards filtered records on the lossy bulk lane. This module
-- keeps the 20k-line buffer, per-level extmark highlights, follow-tail and the
-- interactive inspection keys described in the plan.
local M = {}

local safe = package.loaded['mh.safe']
if not safe then
  safe = dofile(vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2)) .. '/safe.lua')
  package.loaded['mh.safe'] = safe
end

local ns = vim.api.nvim_create_namespace('mh_log')
local states = {}
local config = { workspace_root = nil, on_resync = nil, request = nil, on_close = nil }
local MAX_LINES = 20000
local MAX_FILE = 50 * 1024 * 1024
local LEVELS = { trace = 1, debug = 2, info = 3, warn = 4, error = 5 }
local NAMES = { 'trace', 'debug', 'info', 'warn', 'error' }
local HL = {
  trace = 'MhTrace',
  debug = 'MhDebug',
  info = 'MhInfo',
  warn = 'MhWarn',
  error = 'MhError',
}

for group, link in pairs({
  MhError = 'DiagnosticError',
  MhWarn = 'DiagnosticWarn',
  MhInfo = 'DiagnosticInfo',
  MhDebug = 'Comment',
  MhTrace = 'Comment',
  MhTimestamp = 'Comment',
  MhTarget = 'Identifier',
}) do
  vim.api.nvim_set_hl(0, group, { link = link, default = true })
end

local function uv()
  return vim.uv or vim.loop
end

local function notify(msg, level)
  vim.notify('mini-harness: ' .. msg, level or vim.log.levels.WARN)
end

local function level_rank(level)
  if type(level) == 'number' then
    return math.max(1, math.min(5, math.floor(level)))
  end
  return LEVELS[tostring(level or 'info'):lower()] or 3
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

-- Secrets must never be rendered, even when the bridge forwards them verbatim.
-- Matching is case-insensitive, so camelCase (`accessToken`, `pairCode`) is covered.
local SECRET_KEYS = { pair_code = true }
local SECRET_KEY_PARTS = { 'token', 'secret', 'password', 'authorization', 'cookie', 'paircode' }

local function is_secret_key(key)
  if type(key) ~= 'string' then
    return false
  end
  local k = key:lower()
  if SECRET_KEYS[k] then
    return true
  end
  for _, part in ipairs(SECRET_KEY_PARTS) do
    if k:find(part, 1, true) then
      return true
    end
  end
  -- Covers api_key / apikey and other *key names.
  return k:match('key$') ~= nil
end

-- Deep copy with secret-bearing keys masked; the source record is left intact.
-- Tables nested deeper than 16 levels are withheld entirely.
local function redact(value, depth)
  depth = depth or 0
  if type(value) ~= 'table' then
    return value
  end
  if depth > 16 then
    return '[REDACTED]'
  end
  if next(value) == nil then
    return value
  end
  local out = {}
  for k, v in pairs(value) do
    if is_secret_key(k) then
      out[k] = '[REDACTED]'
    else
      out[k] = redact(v, depth + 1)
    end
  end
  return out
end

-- Case-insensitive `word` as a Lua pattern, e.g. "pair_code" -> "[Pp][Aa]...".
local function ci(word)
  return (word:gsub('%a', function(c)
    return '[' .. c:lower() .. c:upper() .. ']'
  end))
end

local SECRET_TEXT = {
  ci('pair_code'),
  ci('paircode'),
  ci('token'),
  ci('secret'),
  ci('password'),
  ci('authorization'),
  ci('cookie'),
  ci('api_key'),
  ci('apikey'),
}

-- Masks secret-looking `key=VALUE`, `key: VALUE`, quoted JSON `"key":"VALUE"`,
-- `mht_*` tokens and `Bearer <credential>` inside free text.
local function scrub_text(text)
  -- Bare values stop at quotes, separators and closing brackets, so a value
  -- already masked in JSON form is not re-matched.
  text = text:gsub('[Bb]earer%s+[^%s",;}%]]+', 'Bearer [REDACTED]')
  text = text:gsub('mht_[%w_%-]+', 'mht_[REDACTED]')
  for _, pat in ipairs(SECRET_TEXT) do
    -- Quoted JSON value: "key":"VALUE" -> "key":"[REDACTED]"
    text = text:gsub('(' .. pat .. '"?%s*[=:]%s*)"[^"]*"', '%1"[REDACTED]"')
    -- Bare value: key=VALUE / key: VALUE / "key":VALUE
    text = text:gsub('(' .. pat .. '"?%s*[=:]%s*)[^%s",;}%]]+', '%1[REDACTED]')
  end
  return text
end

local function fmt_time(ms)
  if type(ms) ~= 'number' then
    return os.date('%H:%M:%S') .. '.000'
  end
  local sec = math.floor(ms / 1000)
  local milli = math.floor(ms - sec * 1000)
  return os.date('%H:%M:%S', sec) .. ('.%03d'):format(milli)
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
    records = {},
    line_records = {},
    last_seq = nil,
    min_level = nil,
    target = nil,
    follow = true,
    pending = 0,
    empty = true,
    stats = {},
    workspace_root = config.workspace_root,
  }
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'hide')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'undolevels', -1)
  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'filetype', 'mh_log')
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://t%d/log'):format(tab))

  local function map(lhs, fn, desc)
    vim.keymap.set('n', lhs, function()
      if vim.api.nvim_buf_is_valid(buf) then
        fn()
      end
    end, { buffer = buf, silent = true, nowait = true, desc = desc })
  end
  for i = 1, 5 do
    map(tostring(i), function()
      M.set_level(st, i)
    end, 'filter ' .. NAMES[i])
  end
  map('L', function()
    M.cycle_level(st)
  end, 'cycle level filter')
  map('T', function()
    M.prompt_target(st)
  end, 'target filter')
  map('/', function()
    vim.api.nvim_feedkeys('/', 'n', false)
  end, 'search')
  map('F', function()
    M.toggle_follow(st)
  end, 'toggle follow')
  map('<CR>', function()
    M.detail(st)
  end, 'record detail')
  map('gf', function()
    M.gf(st)
  end, 'open file:line')
  map('C', function()
    M.clear(st)
  end, 'clear log')
  map('E', function()
    M.export_prompt(st)
  end, 'export log')
  map('q', function()
    M.close(st)
  end, 'close log')

  vim.api.nvim_create_autocmd({ 'CursorMoved', 'WinScrolled' }, {
    buffer = buf,
    callback = function()
      M.clear_badge(st)
    end,
    desc = 'mini-harness log follow badge',
  })
  states[tab] = st
  return st
end

local function format_record(rec)
  local level = tostring(rec.level or 'info'):lower()
  local target = tostring(rec.target or '')
  local msg = scrub_text(tostring(rec.message or rec.msg or ''))
  msg = msg:gsub('[\r\n]', '⏎')
  local line = ('%s %-5s %s: %s'):format(fmt_time(rec.ts_ms), level:upper(), target, msg)
  if rec.file_line then
    line = line .. ' (' .. scrub_text(tostring(rec.file_line)) .. ')'
  end
  if type(rec.fields) == 'table' then
    local parts = {}
    for key, value in pairs(redact(rec.fields)) do
      parts[#parts + 1] = tostring(key) .. '=' .. scrub_text(tostring(value))
    end
    if #parts > 0 then
      table.sort(parts)
      line = line .. ' ' .. table.concat(parts, ' ')
    end
  end
  local repeats = tonumber(rec.repeat_count) or 1
  if repeats > 1 then
    line = line .. (' (×%d)'):format(repeats)
  end
  return line, level, target
end

local function highlight_line(st, row, level, target)
  local buf = st.buf
  pcall(vim.api.nvim_buf_set_extmark, buf, ns, row, 0, { end_col = 12, hl_group = 'MhTimestamp' })
  pcall(vim.api.nvim_buf_set_extmark, buf, ns, row, 13, {
    end_col = 18,
    hl_group = HL[level] or 'MhInfo',
  })
  if target ~= '' then
    pcall(vim.api.nvim_buf_set_extmark, buf, ns, row, 19, {
      end_col = 19 + #target,
      hl_group = 'MhTarget',
    })
  end
end

function M.matches(st, rec)
  if st.min_level and level_rank(rec.level) < st.min_level then
    return false
  end
  if st.target and st.target ~= '' then
    local target = tostring(rec.target or '')
    if not target:find(st.target, 1, true) then
      return false
    end
  end
  return true
end

local function append_raw(st, line, rec, level, target)
  local buf = st.buf
  if not safe.buf_ok(buf) then
    return
  end
  if st.empty then
    safe.set_lines(buf, 0, -1, { line })
    st.empty = false
  else
    safe.set_lines(buf, -1, -1, { line })
  end
  safe.set_bo(buf, 'modifiable', false)
  local row = vim.api.nvim_buf_line_count(buf) - 1
  highlight_line(st, row, level, target)
  st.line_records[row + 1] = rec
end

function M.append_record(st, rec)
  local line, level, target = format_record(rec)
  append_raw(st, line, rec, level, target)
end

--- Trim to 20,000 lines (and the matching record prefix).
function M.trim(st)
  local buf = st.buf
  if not safe.buf_ok(buf) then
    return 0
  end
  local count = vim.api.nvim_buf_line_count(buf)
  local excess = count - MAX_LINES
  if excess > 0 then
    safe.set_lines(buf, 0, excess, {})
    local shifted = {}
    for line, rec in pairs(st.line_records) do
      if line > excess then
        shifted[line - excess] = rec
      end
    end
    st.line_records = shifted
  end
  if #st.records > MAX_LINES then
    local drop = #st.records - MAX_LINES
    local kept = {}
    for i = drop + 1, #st.records do
      kept[#kept + 1] = st.records[i]
    end
    st.records = kept
  end
  return count - excess
end

function M.render(st)
  local lines, recs, metas = {}, {}, {}
  for _, rec in ipairs(st.records) do
    if M.matches(st, rec) then
      local line, level, target = format_record(rec)
      lines[#lines + 1] = line
      recs[#recs + 1] = rec
      metas[#metas + 1] = { level, target }
    end
  end
  if #lines == 0 then
    lines = { '' }
    st.empty = true
  else
    st.empty = false
  end
  if not safe.buf_ok(st.buf) then
    return 0
  end
  safe.set_lines(st.buf, 0, -1, lines)
  safe.set_bo(st.buf, 'modifiable', false)
  vim.api.nvim_buf_clear_namespace(st.buf, ns, 0, -1)
  st.line_records = {}
  for i, rec in ipairs(recs) do
    st.line_records[i] = rec
    highlight_line(st, i - 1, metas[i][1], metas[i][2])
  end
  M.trim(st)
  return #lines
end

function M.set_level(st, rank)
  st.min_level = rank
  M.render(st)
  return rank
end

function M.cycle_level(st)
  local next_rank = (st.min_level or 0) + 1
  if next_rank > 5 then
    next_rank = nil
  end
  st.min_level = next_rank
  M.render(st)
  return next_rank
end

function M.prompt_target(st)
  vim.ui.input({ prompt = 'log target> ' }, function(value)
    st.target = (value and value ~= '') and vim.trim(value) or nil
    M.render(st)
  end)
end

function M.toggle_follow(st)
  st.follow = not st.follow
  notify('log follow ' .. (st.follow and 'on' or 'off'), vim.log.levels.INFO)
  return st.follow
end

local function set_win_winbar(win, text)
  if not safe.win_ok(win) then
    return
  end
  local base = vim.w[win].mh_sidebar_winbar
  if base and base ~= '' then
    safe.set_wo(win, 'winbar', (text ~= '' and (base .. ' ' .. text)) or base)
  else
    safe.set_wo(win, 'winbar', text)
  end
end

local function set_winbar(st, text)
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    set_win_winbar(win, text)
  end
end

function M.follow_new(st, appended)
  if appended == nil or appended <= 0 or not safe.buf_ok(st.buf) then
    return
  end
  local last = vim.api.nvim_buf_line_count(st.buf)
  local wins = vim.fn.win_findbuf(st.buf)
  if #wins == 0 then
    return
  end
  for _, win in ipairs(wins) do
    local ok, cur = pcall(vim.api.nvim_win_get_cursor, win)
    local at_bottom = ok and cur[1] >= last - appended
    if st.follow and at_bottom then
      safe.set_cursor(win, { last, 0 })
    else
      st.pending = st.pending + appended
      set_win_winbar(win, ('▼ %d new'):format(st.pending))
    end
  end
end

function M.clear_badge(st)
  if st.pending == 0 or not safe.buf_ok(st.buf) then
    return
  end
  local last = vim.api.nvim_buf_line_count(st.buf)
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    local ok, cur = pcall(vim.api.nvim_win_get_cursor, win)
    if ok and cur[1] >= last then
      st.pending = 0
      set_win_winbar(win, '')
    end
  end
end

function M.follow_bottom(st)
  if not safe.buf_ok(st.buf) then
    return
  end
  local last = vim.api.nvim_buf_line_count(st.buf)
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    safe.set_cursor(win, { last, 0 })
  end
  st.pending = 0
  set_winbar(st, '')
end

function M.on_snapshot(params, tab)
  local st = get_state(tab, true)
  params = params or {}
  local records = params.records or params.logs or params.entries or {}
  st.records = {}
  for _, rec in ipairs(records) do
    if type(rec) == 'table' then
      st.records[#st.records + 1] = rec
    end
  end
  st.last_seq = params.seq
  if st.last_seq == nil then
    for i = #st.records, 1, -1 do
      if st.records[i].seq ~= nil then
        st.last_seq = st.records[i].seq
        break
      end
    end
  end
  if params.stats then
    st.stats = params.stats
  end
  M.render(st)
  M.follow_bottom(st)
  return st
end

function M.on_append(params, tab)
  local st = get_state(tab, true)
  params = params or {}
  local prev = params.prev_sent
  if prev ~= nil and st.last_seq ~= nil and prev ~= st.last_seq then
    if config.on_resync then
      pcall(config.on_resync, st.tab, st.last_seq, prev)
    end
    return false
  end
  local records = params.records or params.logs or params.entries or {}
  local appended = 0
  for _, rec in ipairs(records) do
    if type(rec) == 'table' then
      st.records[#st.records + 1] = rec
      if M.matches(st, rec) then
        M.append_record(st, rec)
        appended = appended + 1
      end
      if rec.seq ~= nil then
        st.last_seq = rec.seq
      end
    end
  end
  if params.seq ~= nil then
    st.last_seq = params.seq
  elseif st.last_seq == nil and prev ~= nil then
    st.last_seq = prev
  end
  M.trim(st)
  M.follow_new(st, appended)
  return true
end

function M.on_dropped(params, tab)
  local st = get_state(tab, true)
  params = params or {}
  local count = params.count or params.n or params.dropped or params.suppressed or 1
  local rec = {
    level = 'warn',
    target = 'mh::log',
    message = ('… %d suppressed (storm)'):format(count),
    synthetic = true,
  }
  st.records[#st.records + 1] = rec
  if M.matches(st, rec) then
    M.append_record(st, rec)
    M.trim(st)
    M.follow_new(st, 1)
  end
  return rec
end

function M.on_stats(params, tab)
  local st = get_state(tab, true)
  st.stats = params or {}
  return st.stats
end

local function record_at_cursor(st)
  local line = vim.api.nvim_win_get_cursor(0)[1]
  return st.line_records[line]
end

function M.detail(st)
  local rec = record_at_cursor(st)
  if not rec then
    notify('no log record on this line', vim.log.levels.INFO)
    return
  end
  local masked = redact(rec)
  local ok, text = pcall(vim.json.encode, masked)
  if not ok then
    text = vim.inspect(masked)
  end
  text = scrub_text(text)
  local buf = vim.api.nvim_create_buf(false, true)
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'wipe')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'modifiable', false)
  safe.set_lines(buf, 0, -1, split_lines(text))
  local width = math.max(20, math.min(vim.o.columns - 4, 90))
  local height = math.max(3, math.min(vim.o.lines - 4, 20))
  local win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    width = width,
    height = height,
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(1, math.floor((vim.o.columns - width) / 2) - 1),
  })
  vim.keymap.set('n', 'q', function()
    safe.close_win(win, true)
  end, { buffer = buf, silent = true, desc = 'close detail' })
  vim.keymap.set('n', '<Esc>', function()
    safe.close_win(win, true)
  end, { buffer = buf, silent = true, desc = 'close detail' })
  return win
end

function M.gf(st)
  local rec = record_at_cursor(st)
  local loc = rec and (rec.file_line or (rec.fields and rec.fields.file_line))
  if not loc then
    notify('no file:line for this record', vim.log.levels.INFO)
    return false
  end
  local file, line = tostring(loc):match('^(.-):(%d+)')
  if not file then
    file = tostring(loc)
  end
  local real = uv().fs_realpath(vim.fn.fnamemodify(file, ':p')) or vim.fn.fnamemodify(file, ':p')
  local root = st.workspace_root or config.workspace_root
  if root and root ~= '' then
    local rroot = uv().fs_realpath(root) or vim.fn.fnamemodify(root, ':p')
    rroot = rroot:gsub('/+$', '')
    if real ~= rroot and real:sub(1, #rroot + 1) ~= rroot .. '/' then
      notify('refusing to open a file outside the workspace: ' .. file, vim.log.levels.ERROR)
      return false
    end
  end
  local stat = uv().fs_stat(real)
  if not stat or stat.type ~= 'file' or (stat.size and stat.size > MAX_FILE) then
    notify('cannot open log location: ' .. file, vim.log.levels.ERROR)
    return false
  end
  vim.cmd.edit({ args = { real } })
  if line then
    safe.set_cursor(vim.api.nvim_get_current_win(), { tonumber(line), 0 })
  end
  return true
end

function M.clear(st)
  st.records = {}
  st.line_records = {}
  st.empty = true
  st.pending = 0
  if not safe.buf_ok(st.buf) then
    return
  end
  safe.set_lines(st.buf, 0, -1, { '' })
  safe.set_bo(st.buf, 'modifiable', false)
  vim.api.nvim_buf_clear_namespace(st.buf, ns, 0, -1)
  set_winbar(st, '')
end

function M.export(st, path)
  if not path or path == '' or not safe.buf_ok(st.buf) then
    return false
  end
  local stat = uv().fs_lstat(path)
  if stat and stat.type == 'link' then
    notify('refusing to write through a symlink: ' .. path, vim.log.levels.ERROR)
    return false
  end
  local fd, err = uv().fs_open(path, 'w', 384)
  if not fd then
    notify('cannot write log: ' .. tostring(err), vim.log.levels.ERROR)
    return false
  end
  local lines = vim.api.nvim_buf_get_lines(st.buf, 0, -1, false)
  uv().fs_write(fd, table.concat(lines, '\n') .. '\n', -1)
  uv().fs_close(fd)
  notify('log exported to ' .. path, vim.log.levels.INFO)
  return true
end

function M.export_prompt(st)
  vim.ui.input({ prompt = 'export log to> ', default = 'mini-harness.log' }, function(path)
    if path and path ~= '' then
      M.export(st, vim.fn.fnamemodify(path, ':p'))
    end
  end)
end

function M.close(st)
  if config.on_close then
    local ok, handled = pcall(config.on_close, st.tab, st)
    if ok and handled then
      return
    end
  end
  if not safe.buf_ok(st.buf) then
    return
  end
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    if #vim.api.nvim_tabpage_list_wins(0) > 1 then
      safe.close_win(win, false)
    else
      pcall(vim.api.nvim_win_set_buf, win, vim.api.nvim_create_buf(false, true))
    end
  end
end

function M.setup(opts)
  opts = opts or {}
  config.workspace_root = opts.workspace_root or config.workspace_root
  config.on_resync = opts.on_resync or config.on_resync
  config.request = opts.request or config.request
  config.on_close = opts.on_close or config.on_close
  for _, st in pairs(states) do
    st.workspace_root = config.workspace_root
  end
end

function M.get(tab)
  return get_state(tab, true).buf
end

function M.state(tab)
  return get_state(tab, true)
end

function M.show(tab)
  local st = get_state(tab, true)
  vim.api.nvim_win_set_buf(0, st.buf)
  return st.buf
end

return M
