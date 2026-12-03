-- Append-only UI log for the mini-harness Neovim frontend.
--
-- Every function here may run inside a luv or fast-event callback, so only
-- plain Lua and `vim.uv` are used (no vim.fn, no non-fast API calls), and
-- logging never raises. Callers must not pass prompt text, RPC params or
-- payloads, or tokens.
local M = {}

local uv = vim.uv or vim.loop

local MAX_BYTES = 2 * 1024 * 1024
local MAX_MESSAGE = 8 * 1024
local DIR_MODE = 448 -- 0700
local FILE_MODE = 384 -- 0600

local function absolute(value)
  if type(value) == 'string' and value:sub(1, 1) == '/' then
    return (value:gsub('/+$', ''))
  end
end

--- Log file path, or nil when neither XDG_STATE_HOME nor HOME is usable.
function M.path()
  local state = absolute(os.getenv('XDG_STATE_HOME'))
  if state then
    return state .. '/mini_harness/nvim-ui.log'
  end
  local home = absolute(os.getenv('HOME'))
  if home then
    return home .. '/.mini_harness/logs/nvim-ui.log'
  end
end

local function make_dirs(dir)
  if uv.fs_stat(dir) then
    return
  end
  local parent = dir:match('^(.*)/[^/]+$')
  if parent and parent ~= '' then
    make_dirs(parent)
  end
  uv.fs_mkdir(dir, DIR_MODE)
end

local function format_entry(level, mod, msg)
  msg = tostring(msg)
  if #msg > MAX_MESSAGE then
    msg = msg:sub(1, MAX_MESSAGE) .. ' (truncated)'
  end
  -- Control bytes are dropped; continuation lines are indented so that every
  -- line starting in column one is a new entry.
  msg = msg:gsub('[%z\1-\8\11-\31\127]', ''):gsub('\n', '\n    ')
  return ('%s [%s] [%s] %s\n'):format(os.date('!%Y-%m-%dT%H:%M:%SZ'), level, tostring(mod), msg)
end

local function write(level, mod, msg)
  local path = M.path()
  if not path then
    return
  end
  local line = format_entry(level, mod, msg)
  make_dirs(path:match('^(.*)/[^/]+$'))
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

local function log(level, mod, msg)
  pcall(write, level, mod, msg)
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
      M.error(mod, debug.traceback(text, 2))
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
