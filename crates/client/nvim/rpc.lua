-- NDJSON JSON-RPC 2.0 client for the `nvim-bridge` child process.
--
-- The bridge hosts one `ReplCore` per Neovim tabpage. Every tab-scoped request
-- and notification therefore carries a `tab` field; the helpers below make
-- that hard to forget, while `request` remains available for custom calls.
local M = {}

local TIMEOUT_MS = 30000
local MAX_LINE = 1024 * 1024
local uv = vim.uv or vim.loop

local log = package.loaded['mh.logger']
if not log then
  log = dofile(vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2)) .. '/logger.lua')
  package.loaded['mh.logger'] = log
end

local job, next_id, partial = nil, 0, ''
local pending, handlers = {}, {}
M.session_id = 's1'

local function notify_error(msg)
  vim.notify('mini-harness: ' .. tostring(msg), vim.log.levels.ERROR)
end

-- Keys whose values must never reach a log line, notification or diagnostic dump.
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

--- Deep copy of `value` with every secret-bearing key replaced by "[REDACTED]".
--- Use this before any RPC params are logged, notified or dumped; the input is
--- never mutated and the bytes sent to the bridge are unaffected. Tables nested
--- deeper than 16 levels are withheld entirely.
function M.redact(value, depth)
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
      out[k] = M.redact(v, depth + 1)
    end
  end
  return out
end

local function finish(id, err, result)
  local entry = pending[id]
  if not entry then
    return
  end
  pending[id] = nil
  if entry.timer then
    pcall(entry.timer.stop, entry.timer)
    pcall(entry.timer.close, entry.timer)
  end
  if err then
    -- The server's message may echo request content, so only the code is logged.
    log.warn('rpc', ('%s failed (code %s)'):format(entry.method, tostring(err.code)))
  end
  if entry.cb then
    log.wrap('rpc ' .. entry.method .. ' callback', entry.cb)(err, result)
  elseif err then
    notify_error(err.message)
  end
end

local function normalize_params(msg)
  local params = msg.params
  if type(params) ~= 'table' then
    params = {}
  end
  -- Accept both {"tab": "t1", "params": {...}} and params.tab.
  if params.tab == nil then
    params.tab = msg.tab or msg.tab_id or msg.tabId
  end
  return params
end

--- Decode and dispatch one complete NDJSON line.
function M.dispatch(line)
  if line == nil or line == '' then
    return
  end
  local ok, msg = pcall(vim.json.decode, line, { luanil = { object = true, array = true } })
  if not ok or type(msg) ~= 'table' then
    log.error('rpc', ('unreadable message from bridge (%d bytes)'):format(#line))
    notify_error('unreadable message from bridge')
    return
  end
  if msg.method then
    local params = normalize_params(msg)
    local handler = handlers[msg.method]
    if handler then
      local success, err = xpcall(handler, function(e)
        log.error('rpc', tostring(msg.method) .. ' handler failed: ' .. debug.traceback(tostring(e), 2))
        return e
      end, params)
      if not success then
        notify_error(msg.method .. ' failed: ' .. tostring(err))
      end
    elseif msg.method == 'ui/quit' then
      M.stop()
      if type(M.on_quit) == 'function' then
        M.on_quit(params)
      elseif vim.env.MINI_HARNESS_NO_QUIT ~= '1' then
        vim.schedule(function()
          pcall(vim.cmd, 'qa!')
        end)
      end
    end
  elseif msg.id ~= nil then
    finish(msg.id, msg.error, msg.result)
  elseif msg.error then
    log.error('rpc', ('bridge error without request id (code %s)'):format(tostring(msg.error.code)))
    notify_error(msg.error.message or tostring(msg.error))
  end
end

-- `data` is split on newlines: the first item continues the previous chunk and
-- the last one is an unfinished line.
function M.feed(data)
  partial = partial .. (data[1] or '')
  for i = 2, #data do
    local line = partial
    partial = data[i] or ''
    M.dispatch(line)
  end
end

function M.set_handlers(h)
  handlers = h or {}
end

function M.is_running()
  return job ~= nil
end

--- Copy params and attach the owning tab (never mutate the caller's table).
function M.with_tab(tab, params)
  if params == nil then
    params = vim.empty_dict()
  elseif type(params) ~= 'table' then
    params = { value = params }
  end
  local tagged = vim.tbl_extend('force', {}, params)
  if tab ~= nil then
    tagged.tab = tab
  elseif next(tagged) == nil then
    tagged = vim.empty_dict()
  end
  return tagged
end

--- Encode a complete request frame. Exposed so tests can inspect framing.
function M.encode(method, params, id)
  -- JSON-RPC params must always be an object, never an empty array.
  if params == nil or (type(params) == 'table' and next(params) == nil) then
    params = vim.empty_dict()
  end
  return vim.json.encode({ jsonrpc = '2.0', id = id, method = method, params = params })
end

function M.encode_tab(method, tab, params, id)
  return M.encode(method, M.with_tab(tab, params), id)
end

function M.request(method, params, cb)
  if not job then
    log.warn('rpc', method .. ' not sent: bridge is not running')
    local err = { code = 0, message = 'bridge is not running; restart the UI' }
    if cb then
      cb(err)
    else
      notify_error(err.message)
    end
    return
  end
  if params == nil then
    params = vim.empty_dict()
  elseif type(params) == 'table' and next(params) == nil then
    params = vim.empty_dict()
  end
  next_id = next_id + 1
  local id = next_id
  local line = M.encode(method, params, id)
  if #line > MAX_LINE then
    log.warn('rpc', method .. ' not sent: request too large')
    notify_error('request too large; shorten it')
    return
  end
  local timer = uv.new_timer()
  pending[id] = { cb = cb, timer = timer, method = method }
  timer:start(TIMEOUT_MS, 0, vim.schedule_wrap(function()
    finish(id, { code = 0, message = method .. ' timed out' })
  end))
  if vim.fn.chansend(job, line .. '\n') == 0 then
    finish(id, { code = 0, message = 'failed to write to bridge' })
  end
  return id
end

--- Tab-scoped request. This is the default for everything after tab/open.
function M.request_tab(method, tab, params, cb)
  if type(params) == 'function' then
    cb = params
    params = nil
  end
  return M.request(method, M.with_tab(tab, params), cb)
end

-- Outbound protocol helpers -------------------------------------------------

function M.ui_init(params, cb)
  return M.request('ui/init', params or {}, cb)
end

function M.tab_open(params, cb)
  if type(params) == 'function' then
    cb = params
    params = nil
  end
  return M.request('tab/open', params or {}, cb)
end

function M.tab_close(tab, params, cb)
  return M.request_tab('tab/close', tab, params, cb)
end

function M.tab_focus(tab, params, cb)
  return M.request_tab('tab/focus', tab, params, cb)
end

function M.repl_submit(tab, text, cb)
  if type(text) == 'table' then
    return M.request_tab('repl/submit', tab, text, cb)
  end
  return M.request_tab('repl/submit', tab, { text = text or '' }, cb)
end

function M.repl_submit_now(tab, text, cb)
  return M.request_tab('repl/submit', tab, { text = text or '', now = true }, cb)
end

function M.repl_steer(tab, text, cb)
  if type(text) == 'table' then
    return M.request_tab('repl/steer', tab, text, cb)
  end
  return M.request_tab('repl/steer', tab, { text = text or '' }, cb)
end

function M.repl_queue_send_now(tab, id, cb)
  local params = type(id) == 'table' and id or { id = id }
  return M.request_tab('repl/queue_send_now', tab, params, cb)
end

function M.repl_queue_drop(tab, id, cb)
  local params = type(id) == 'table' and id or { id = id }
  return M.request_tab('repl/queue_drop', tab, params, cb)
end

function M.repl_queue_clear(tab, params, cb)
  return M.request_tab('repl/queue_clear', tab, params or {}, cb)
end

function M.repl_cancel(tab, params, cb)
  return M.request_tab('repl/cancel', tab, params, cb)
end

function M.repl_complete(tab, params, cb)
  return M.request_tab('repl/complete', tab, params, cb)
end

function M.approval_decide(tab, params, cb)
  return M.request_tab('approval/decide', tab, params, cb)
end

function M.ui_pick_result(tab, params, cb)
  return M.request_tab('ui/pick_result', tab, params, cb)
end

function M.view_resync(tab, params, cb)
  return M.request_tab('view/resync', tab, params, cb)
end

function M.log_subscribe(tab, params, cb)
  return M.request_tab('log/subscribe', tab, params, cb)
end

function M.log_resync(tab, params, cb)
  return M.request_tab('log/resync', tab, params, cb)
end

function M.log_clear(tab, params, cb)
  return M.request_tab('log/clear', tab, params, cb)
end

function M.log_export(tab, params, cb)
  if type(params) == 'string' then
    params = { path = params }
  end
  return M.request_tab('log/export', tab, params, cb)
end

function M.log_get(tab, params, cb)
  if type(params) == 'number' or type(params) == 'string' then
    params = { seq = params }
  end
  return M.request_tab('log/get', tab, params, cb)
end

function M.panel_action(tab, params, cb)
  return M.request_tab('panel/action', tab, params, cb)
end

function M.cast_open(tab, params, cb)
  return M.request_tab('cast/open', tab, params, cb)
end

function M.cast_ctl(tab, params, cb)
  return M.request_tab('cast/ctl', tab, params, cb)
end

function M.cast_close(tab, params, cb)
  return M.request_tab('cast/close', tab, params, cb)
end

function M.shell_input(tab, data, cb)
  if type(data) == 'table' then
    return M.request_tab('shell/input', tab, data, cb)
  end
  return M.request_tab('shell/input', tab, { data = data or '' }, cb)
end

function M.shell_resize(tab, params, cb)
  return M.request_tab('shell/resize', tab, params, cb)
end

function M.shell_close(tab, params, cb)
  return M.request_tab('shell/close', tab, params, cb)
end

function M.sessions_list(tab, opts, cb)
  return M.request_tab('sessions/list', tab, opts, cb)
end

-- Sessions are global history, so a preview carries no tab.
function M.sessions_preview(id, cb)
  return M.request('sessions/preview', { id = id }, cb)
end

--- `new_tab` makes the bridge open the session in a fresh tab and return its id.
function M.sessions_resume(tab, id, new_tab, cb)
  return M.request_tab('sessions/resume', tab, { id = id, new_tab = new_tab == true }, cb)
end

-- Admin HTTP API helpers (all URLs/auth live in Rust; Lua passes domain args only) --

function M.admin_workers_refresh(tab, cb)
  return M.request_tab('admin/workers_refresh', tab, {}, cb)
end

function M.admin_worker_control(tab, params, cb)
  return M.request_tab('admin/worker_control', tab, params, cb)
end

function M.admin_approval_decide(tab, params, cb)
  return M.request_tab('admin/approval_decide', tab, params, cb)
end

function M.admin_recording_open(tab, params, cb)
  return M.request_tab('admin/recording_open', tab, params, cb)
end

function M.admin_tokens_list(tab, cb)
  return M.request_tab('admin/tokens_list', tab, {}, cb)
end

function M.admin_token_create(tab, params, cb)
  return M.request_tab('admin/token_create', tab, params, cb)
end

function M.admin_token_action(tab, params, cb)
  return M.request_tab('admin/token_action', tab, params, cb)
end

function M.admin_connections_list(tab, cb)
  return M.request_tab('admin/connections_list', tab, {}, cb)
end

function M.admin_connection_disconnect(tab, params, cb)
  return M.request_tab('admin/connection_disconnect', tab, params, cb)
end

function M.admin_audit_query(tab, params, cb)
  return M.request_tab('admin/audit_query', tab, params, cb)
end

function M.admin_provision_list(tab, cb)
  return M.request_tab('admin/provision_list', tab, {}, cb)
end

function M.admin_provision_approve(tab, params, cb)
  return M.request_tab('admin/provision_approve', tab, params, cb)
end

function M.admin_provision_deny(tab, params, cb)
  return M.request_tab('admin/provision_deny', tab, params, cb)
end

--- The command arrives later as an `admin/provision_claimed` notification.
function M.admin_provision_claim(tab, params, cb)
  return M.request_tab('admin/provision_claim', tab, params, cb)
end

--- `params` is `{ line = ... }` (flags then brief) or `{ brief = ... }`.
function M.design_start(tab, params, cb)
  return M.request_tab('design/start', tab, params, cb)
end

-- A reply is addressed by design id, so it carries no tab.
function M.design_reply(params, cb)
  return M.request('design/reply', params, cb)
end

-- Settings and account quota are bridge-global, so they carry no tab.
function M.settings_get(cb)
  return M.request('settings/get', {}, cb)
end

--- `params` is `{ key = ..., value = ..., rev = ... }`.
function M.settings_update(params, cb)
  return M.request('settings/update', params, cb)
end

function M.accounts_usage(backend, cb)
  return M.request('accounts/usage', { backend = backend }, cb)
end

--- Backward-compatible single-session action helper.
function M.ui_action(name, args, cb)
  if next(args or {}) == nil then
    args = vim.empty_dict()
  end
  return M.request('ui/action', { action = name, args = args }, cb)
end

M.action = M.ui_action

-- Lifecycle -----------------------------------------------------------------

function M.start(opts)
  handlers = opts.handlers or handlers
  local cmd = { opts.bin, 'nvim-bridge' }
  vim.list_extend(cmd, opts.args or {})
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
      local report = code == 0 and log.info or log.error
      report('rpc', ('bridge exited with code %d'):format(code))
      for request_id in pairs(pending) do
        finish(request_id, { code = 0, message = 'bridge exited' })
      end
      if vim.v.exiting == vim.NIL and code ~= 0 then
        notify_error(('bridge exited with code %d\n%s'):format(code, table.concat(stderr_tail, '\n')))
      end
    end,
  })
  if id <= 0 then
    log.error('rpc', 'cannot start bridge')
    notify_error('cannot start bridge: ' .. tostring(opts.bin))
    return
  end
  job = id
  log.info('rpc', 'bridge started')
  local version = vim.version()
  M.ui_init({
    protocol = 1,
    nvim_version = ('%d.%d.%d'):format(version.major, version.minor, version.patch),
    width = vim.o.columns,
    height = vim.o.lines,
    panels = opts.panels or {
      'workers',
      'servers',
      'approvals',
      'recordings',
      'debug',
      'settings',
      'tokens',
      'connections',
      'audit',
    },
    tab = opts.tab,
  }, function(err, result)
    if err then
      notify_error(err.message)
      return
    end
    if result and result.session_id then
      M.session_id = result.session_id
    end
    if opts.on_ready then
      opts.on_ready(result or {})
    end
  end)
end

-- Canonical method -> helper table (handy for introspection and tests).
M.methods = {
  ['ui/init'] = M.ui_init,
  ['tab/open'] = M.tab_open,
  ['tab/close'] = M.tab_close,
  ['tab/focus'] = M.tab_focus,
  ['repl/submit'] = M.repl_submit,
  ['repl/steer'] = M.repl_steer,
  ['repl/queue_send_now'] = M.repl_queue_send_now,
  ['repl/queue_drop'] = M.repl_queue_drop,
  ['repl/queue_clear'] = M.repl_queue_clear,
  ['repl/cancel'] = M.repl_cancel,
  ['repl/complete'] = M.repl_complete,
  ['approval/decide'] = M.approval_decide,
  ['ui/pick_result'] = M.ui_pick_result,
  ['view/resync'] = M.view_resync,
  ['log/subscribe'] = M.log_subscribe,
  ['log/resync'] = M.log_resync,
  ['log/clear'] = M.log_clear,
  ['log/export'] = M.log_export,
  ['log/get'] = M.log_get,
  ['panel/action'] = M.panel_action,
  ['cast/open'] = M.cast_open,
  ['cast/ctl'] = M.cast_ctl,
  ['cast/close'] = M.cast_close,
  ['shell/input'] = M.shell_input,
  ['shell/resize'] = M.shell_resize,
  ['shell/close'] = M.shell_close,
  ['sessions/list'] = M.sessions_list,
  ['sessions/preview'] = M.sessions_preview,
  ['sessions/resume'] = M.sessions_resume,
  ['admin/workers_refresh'] = M.admin_workers_refresh,
  ['admin/worker_control'] = M.admin_worker_control,
  ['admin/approval_decide'] = M.admin_approval_decide,
  ['admin/recording_open'] = M.admin_recording_open,
  ['admin/tokens_list'] = M.admin_tokens_list,
  ['admin/token_create'] = M.admin_token_create,
  ['admin/token_action'] = M.admin_token_action,
  ['admin/connections_list'] = M.admin_connections_list,
  ['admin/connection_disconnect'] = M.admin_connection_disconnect,
  ['admin/audit_query'] = M.admin_audit_query,
  ['admin/provision_list'] = M.admin_provision_list,
  ['admin/provision_approve'] = M.admin_provision_approve,
  ['admin/provision_deny'] = M.admin_provision_deny,
  ['admin/provision_claim'] = M.admin_provision_claim,
  ['design/start'] = M.design_start,
  ['design/reply'] = M.design_reply,
  ['ui/action'] = M.ui_action,
}

-- Closing stdin tells the bridge to cancel its session and exit.
function M.stop()
  if job then
    local id = job
    job = nil
    pcall(vim.fn.chanclose, id, 'stdin')
    pcall(vim.fn.jobwait, { id }, 3000)
  end
  for request_id in pairs(pending) do
    finish(request_id, { code = 0, message = 'bridge stopped' })
  end
end

return M
