-- Append-only structured JSONL UI log for the mini-harness Neovim frontend.
--
-- Every function here may run inside a luv or fast-event callback, so only
-- plain Lua, `vim.uv`, `vim.json`, and `pcall`-guarded state reads are used,
-- and logging never raises. Callers must not pass prompt text, RPC params or
-- payloads, or tokens.
local M = {}

local uv = vim.uv or vim.loop

local MAX_BYTES = 2 * 1024 * 1024
local MAX_MESSAGE = 8 * 1024
local DIR_MODE = 448 -- 0700
local FILE_MODE = 384 -- 0600

local function absolute(value)
  if type(value) == 'string' and value:sub(1, 1) == '/' then
    local stripped = value:gsub('/+$', '')
    if stripped == '' then
      return '/'
    end
    return stripped
  end
end

--- Log file path, or nil when MINI_HARNESS_NVIM_LOG, XDG_STATE_HOME, and HOME are unusable.
function M.path()
  local override = absolute(os.getenv('MINI_HARNESS_NVIM_LOG'))
  if override then
    return override
  end
  local state = absolute(os.getenv('XDG_STATE_HOME'))
  if state then
    return state .. '/mini_harness/nvim-ui.jsonl'
  end
  local home = absolute(os.getenv('HOME'))
  if home then
    return home .. '/.mini_harness/logs/nvim-ui.jsonl'
  end
end

local function make_dirs(dir)
  if not dir or dir == '' or dir == '/' or uv.fs_stat(dir) then
    return
  end
  local parent = dir:match('^(.*)/[^/]+$')
  if parent and parent ~= '' then
    make_dirs(parent)
  end
  uv.fs_mkdir(dir, DIR_MODE)
end

local function truncate(value)
  local text = tostring(value)
  if #text > MAX_MESSAGE then
    text = text:sub(1, MAX_MESSAGE) .. ' (truncated)'
  end
  return text
end

local function encode_entry(entry)
  local ok, json = pcall(vim.json.encode, entry)
  if ok and type(json) == 'string' then
    return json .. '\n'
  end
  -- Fallback if any string contains invalid UTF-8 bytes that vim.json.encode rejects.
  local sanitized = {}
  for k, v in pairs(entry) do
    if type(v) == 'string' then
      sanitized[k] = v:gsub('[%z\1-\8\11-\31\127-\255]', '?')
    else
      sanitized[k] = v
    end
  end
  local ok2, json2 = pcall(vim.json.encode, sanitized)
  if ok2 and type(json2) == 'string' then
    return json2 .. '\n'
  end
  return nil
end

local function capture_ctx()
  local ctx = {}
  local ok_m, mode_info = pcall(vim.api.nvim_get_mode)
  if ok_m and type(mode_info) == 'table' and mode_info.mode ~= nil then
    ctx.mode = mode_info.mode
  end
  local ok_t, tab = pcall(vim.api.nvim_get_current_tabpage)
  if ok_t and tab ~= nil then
    ctx.tab = tab
  end
  local ok_w, win = pcall(vim.api.nvim_get_current_win)
  if ok_w and win ~= nil then
    ctx.win = win
    local ok_c, cursor = pcall(vim.api.nvim_win_get_cursor, win)
    if ok_c and type(cursor) == 'table' then
      ctx.cursor = { cursor[1], cursor[2] }
    end
  end
  local ok_b, buf = pcall(vim.api.nvim_get_current_buf)
  if ok_b and buf ~= nil then
    ctx.buf = buf
    local ok_ft, ft = pcall(function()
      return vim.bo[buf].filetype
    end)
    if ok_ft and type(ft) == 'string' then
      ctx.ft = ft
    end
    local ok_mod, modifiable = pcall(function()
      return vim.bo[buf].modifiable
    end)
    if ok_mod and type(modifiable) == 'boolean' then
      ctx.modifiable = modifiable
    end
  end
  if next(ctx) == nil then
    return nil
  end
  return ctx
end

local function write_entry(entry)
  local path = M.path()
  if not path then
    return
  end
  local line = encode_entry(entry)
  if not line then
    return
  end
  local dir = path:match('^(.*)/[^/]+$')
  if dir and dir ~= '' then
    make_dirs(dir)
  end
  local stat = uv.fs_lstat(path)
  if stat then
    -- Never follow a planted symlink or block on a FIFO.
    if stat.type ~= 'file' then
      return
    end
    if stat.size + #line > MAX_BYTES then
      uv.fs_rename(path, path .. '.1')
    end
  end
  local fd = uv.fs_open(path, 'a', FILE_MODE)
  if not fd then
    return
  end
  uv.fs_fchmod(fd, FILE_MODE)
  uv.fs_write(fd, line, -1)
  uv.fs_close(fd)
end

local function build_entry(level, mod, msg, extra)
  local entry = {
    ts = os.date('!%Y-%m-%dT%H:%M:%SZ'),
    level = level,
    mod = tostring(mod),
    msg = truncate(msg),
  }
  if type(extra) == 'table' then
    if extra.traceback ~= nil then
      entry.traceback = truncate(extra.traceback)
    end
    if extra.event ~= nil then
      entry.event = tostring(extra.event)
    end
  end
  if level == 'WARN' or level == 'ERROR' then
    entry.ctx = capture_ctx()
  end
  return entry
end

local function log(level, mod, msg, extra)
  pcall(function()
    write_entry(build_entry(level, mod, msg, extra))
  end)
end

function M.session_start(extra)
  pcall(function()
    local entry = {
      ts = os.date('!%Y-%m-%dT%H:%M:%SZ'),
      level = 'INFO',
      mod = 'init',
      event = 'session_start',
    }
    local ok_v, v = pcall(vim.version)
    if ok_v and type(v) == 'table' then
      entry.nvim_version = ('%d.%d.%d'):format(v.major or 0, v.minor or 0, v.patch or 0)
    end
    local ok_col, cols = pcall(function()
      return vim.o.columns
    end)
    if ok_col then
      entry.columns = cols
    end
    local ok_lin, lines = pcall(function()
      return vim.o.lines
    end)
    if ok_lin then
      entry.lines = lines
    end
    local ok_cwd, cwd = pcall(uv.cwd)
    if ok_cwd and cwd then
      entry.cwd = cwd
    end
    local ok_pid, pid = pcall(uv.os_getpid)
    if ok_pid and pid then
      entry.pid = pid
    end
    if type(extra) == 'table' then
      for k, val in pairs(extra) do
        entry[k] = val
      end
    end
    write_entry(entry)
  end)
end

function M.info(mod, msg)
  log('INFO', mod, msg)
end

function M.warn(mod, msg)
  log('WARN', mod, msg)
end

function M.error(mod, msg)
  log('ERROR', mod, msg)
end

function M.debug(mod, msg)
  log('DEBUG', mod, msg)
end

--- Wrap a callback: errors are logged with a traceback instead of reaching the UI.
function M.wrap(mod, fn)
  return function(...)
    local args, count = { ... }, select('#', ...)
    local results
    local function run()
      return fn(unpack(args, 1, count))
    end
    local function trace(err)
      local text = tostring(err)
      log('ERROR', mod, text, { traceback = debug.traceback(text, 2) })
      pcall(vim.schedule, function()
        vim.notify(
          ('mini-harness: %s failed: %s (details: :MhUiLog)'):format(mod, text:match('^[^\n]*')),
          vim.log.levels.ERROR
        )
      end)
    end
    results = { xpcall(run, trace) }
    if results[1] then
      return unpack(results, 2, table.maxn(results))
    end
  end
end

return M
