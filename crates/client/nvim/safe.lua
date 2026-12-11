-- Safe wrappers around the Neovim API plus a cached module loader.
--
-- Every helper tolerates stale handles and nil / wrongly typed input: UI events
-- arrive asynchronously, so a window or buffer can be gone by the time a
-- callback runs.
local M = {}

local api = vim.api
local uv = vim.uv or vim.loop

local source = debug.getinfo(1, 'S').source:sub(2)
local root = vim.fs.dirname(vim.fn.fnamemodify(source, ':p'))

local NOTIFY_INTERVAL_MS = 2000
local last_notify = {}

M.root = root

--- Load `<plugin root>/<rel>.lua` once; later calls return the cached module.
function M.load(rel)
  local name = 'mh.' .. rel
  local mod = package.loaded[name]
  if mod == nil then
    mod = dofile(root .. '/' .. rel .. '.lua')
    package.loaded[name] = mod
  end
  return mod
end

function M.buf_ok(b)
  return type(b) == 'number' and api.nvim_buf_is_valid(b)
end

function M.win_ok(w)
  return type(w) == 'number' and api.nvim_win_is_valid(w)
end

function M.tbl(x)
  if type(x) == 'table' then
    return x
  end
  return {}
end

function M.str(x, d)
  local kind = type(x)
  if kind == 'string' then
    return x
  end
  if kind == 'number' or kind == 'boolean' then
    return tostring(x)
  end
  return d or ''
end

function M.num(x, d)
  return tonumber(x) or d or 0
end

function M.set_bo(buf, name, val)
  if not M.buf_ok(buf) then
    return false
  end
  return (pcall(api.nvim_set_option_value, name, val, { buf = buf }))
end

--- Window-local set (like `:setlocal`), so float options do not leak.
function M.set_wo(win, name, val)
  if not M.win_ok(win) then
    return false
  end
  return (pcall(api.nvim_set_option_value, name, val, { win = win, scope = 'local' }))
end

-- Buffer lines may not contain newlines: split them and stringify the rest.
local function flatten(lines)
  if type(lines) ~= 'table' then
    lines = lines == nil and {} or { lines }
  end
  local out = {}
  for _, line in ipairs(lines) do
    line = type(line) == 'string' and line or tostring(line)
    if line:find('\n', 1, true) then
      vim.list_extend(out, vim.split(line, '\n', { plain = true }))
    else
      out[#out + 1] = line
    end
  end
  return out
end

--- Replace lines, temporarily enabling 'modifiable' and restoring its old value.
function M.set_lines(buf, s, e, lines)
  if not M.buf_ok(buf) then
    return false
  end
  local ok_mod, was = pcall(api.nvim_get_option_value, 'modifiable', { buf = buf })
  M.set_bo(buf, 'modifiable', true)
  local ok = pcall(api.nvim_buf_set_lines, buf, s or 0, e or -1, false, flatten(lines))
  if ok_mod and was == false then
    M.set_bo(buf, 'modifiable', false)
  end
  return ok
end

function M.close_win(win, force)
  if not M.win_ok(win) then
    return false
  end
  return (pcall(api.nvim_win_close, win, force == true))
end

function M.del_buf(buf)
  if not M.buf_ok(buf) then
    return false
  end
  return (pcall(api.nvim_buf_delete, buf, { force = true }))
end

--- `pos` is {row, col}; the row is clamped to the buffer's line count.
function M.set_cursor(win, pos)
  if not M.win_ok(win) or type(pos) ~= 'table' then
    return false
  end
  local count = api.nvim_buf_line_count(api.nvim_win_get_buf(win))
  local row = math.max(1, math.min(math.floor(M.num(pos[1], 1)), math.max(1, count)))
  local col = math.max(0, math.floor(M.num(pos[2], 0)))
  return (pcall(api.nvim_win_set_cursor, win, { row, col }))
end

--- Feed key notation (e.g. '<Tab>'). Nothing is fed if the translation fails.
function M.feedkeys(keys, mode)
  local ok, tc = pcall(api.nvim_replace_termcodes, keys, true, false, true)
  if ok and type(tc) == 'string' then
    return (pcall(api.nvim_feedkeys, tc, mode or 'n', false))
  end
  return false
end

local function report(ctx, err)
  local text = tostring(err)
  pcall(function()
    M.load('logger').error(ctx, text)
  end)
  local now = uv.now()
  if last_notify[ctx] and now - last_notify[ctx] < NOTIFY_INTERVAL_MS then
    return
  end
  last_notify[ctx] = now
  pcall(vim.schedule, function()
    vim.notify(
      ('mini-harness: %s failed: %s (details: :MhUiLog)'):format(ctx, text:match('^[^\n]*')),
      vim.log.levels.ERROR
    )
  end)
end

local function protected(ctx, fn, ...)
  local res = { pcall(fn, ...) }
  if not res[1] then
    report(ctx, res[2])
  end
  return unpack(res, 1, table.maxn(res))
end

--- pcall with logging and a rate-limited notification. Returns ok, result...
function M.call(fn, ...)
  return protected('ui callback', fn, ...)
end

--- Turn `fn` into a callback that never raises; returns fn's results on success.
function M.wrap(fn, ctx)
  ctx = ctx or 'ui callback'
  local function unwrap(ok, ...)
    if ok then
      return ...
    end
  end
  return function(...)
    return unwrap(protected(ctx, fn, ...))
  end
end

function M.schedule(fn)
  vim.schedule(M.wrap(fn))
end

function M.augroup(name)
  return api.nvim_create_augroup(name, { clear = true })
end

return M
