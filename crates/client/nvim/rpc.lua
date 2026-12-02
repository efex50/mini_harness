-- NDJSON JSON-RPC 2.0 client for the `nvim-bridge` child process.
local M = {}

local TIMEOUT_MS = 30000
local MAX_LINE = 1024 * 1024

local job, next_id, partial = nil, 0, ''
local pending, handlers = {}, {}
M.session_id = 's1'

local function notify_error(msg)
  vim.notify('mini-harness: ' .. msg, vim.log.levels.ERROR)
end

local function finish(id, err, result)
  local entry = pending[id]
  if not entry then
    return
  end
  pending[id] = nil
  entry.timer:stop()
  entry.timer:close()
  if entry.cb then
    entry.cb(err, result)
  elseif err then
    notify_error(err.message)
  end
end

local function dispatch(line)
  if line == '' then
    return
  end
  local ok, msg = pcall(vim.json.decode, line, { luanil = { object = true, array = true } })
  if not ok or type(msg) ~= 'table' then
    notify_error('unreadable message from bridge')
    return
  end
  if msg.method then
    local handler = handlers[msg.method]
    if handler then
      local success, err = pcall(handler, msg.params or {})
      if not success then
        notify_error(msg.method .. ' failed: ' .. tostring(err))
      end
    end
  elseif msg.id ~= nil then
    finish(msg.id, msg.error, msg.result)
  elseif msg.error then
    notify_error(msg.error.message)
  end
end

-- `data` is split on newlines: the first item continues the previous chunk and the
-- last one is an unfinished line.
function M.feed(data)
  partial = partial .. data[1]
  for i = 2, #data do
    local line = partial
    partial = data[i]
    dispatch(line)
  end
end

function M.set_handlers(h)
  handlers = h
end

function M.request(method, params, cb)
  if not job then
    notify_error('bridge is not running; restart the UI')
    return
  end
  next_id = next_id + 1
  local id = next_id
  local line = vim.json.encode({ jsonrpc = '2.0', id = id, method = method, params = params })
  if #line > MAX_LINE then
    notify_error('request too large; shorten it')
    return
  end
  local timer = vim.uv.new_timer()
  pending[id] = { cb = cb, timer = timer }
  timer:start(TIMEOUT_MS, 0, vim.schedule_wrap(function()
    finish(id, { code = 0, message = method .. ' timed out' })
  end))
  if vim.fn.chansend(job, line .. '\n') == 0 then
    finish(id, { code = 0, message = 'failed to write to bridge' })
  end
end

function M.action(name, args, cb)
  if next(args) == nil then
    args = vim.empty_dict()
  end
  M.request('ui/action', { action = name, args = args }, cb)
end

function M.start(opts)
  handlers = opts.handlers
  local cmd = { opts.bin, 'nvim-bridge' }
  vim.list_extend(cmd, opts.args)
  local stderr_tail = {}
  local id = vim.fn.jobstart(cmd, {
    rpc = false,
    on_stdout = function(_, data)
      M.feed(data)
    end,
    on_stderr = function(_, data)
      for _, line in ipairs(data) do
        if line ~= '' then
          table.insert(stderr_tail, line)
          if #stderr_tail > 10 then
            table.remove(stderr_tail, 1)
          end
        end
      end
    end,
    on_exit = function(_, code)
      job = nil
      for request_id in pairs(pending) do
        finish(request_id, { code = 0, message = 'bridge exited' })
      end
      if vim.v.exiting == vim.NIL and code ~= 0 then
        notify_error(('bridge exited with code %d\n%s'):format(code, table.concat(stderr_tail, '\n')))
      end
    end,
  })
  if id <= 0 then
    notify_error('cannot start bridge: ' .. opts.bin)
    return
  end
  job = id
  local version = vim.version()
  M.request('ui/init', {
    protocol = 1,
    nvim_version = ('%d.%d.%d'):format(version.major, version.minor, version.patch),
    width = vim.o.columns,
    height = vim.o.lines,
    panels = { 'chat', 'workers', 'approvals', 'settings', 'logs' },
  }, function(err, result)
    if err then
      notify_error(err.message)
      return
    end
    M.session_id = result.session_id
    if opts.on_ready then
      opts.on_ready(result)
    end
  end)
end

-- Closing stdin tells the bridge to cancel its session and exit.
function M.stop()
  if job then
    local id = job
    vim.fn.chanclose(id, 'stdin')
    vim.fn.jobwait({ id }, 3000)
    job = nil
  end
end

return M
