-- Native diffthis approval view. Rust alone decides whether an approval id is valid.
--
-- Approvals must be hash-bound ("approve exactly what you saw") and must work
-- from any editor mode.  A diff lives in its own tabpage; closing it always
-- restores the tab/window the user came from and removes the orphan tab.
local M = {}

local safe = package.loaded['mh.safe']
if not safe then
  safe = dofile(vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2)) .. '/safe.lua')
  package.loaded['mh.safe'] = safe
end

local requests, views = {}, {}
local action = function() end
local decider = nil

local function notify(msg, level)
  vim.notify('mini-harness: ' .. tostring(msg), level or vim.log.levels.ERROR)
end

function M.setup(opts)
  opts = opts or {}
  if opts.action then
    action = opts.action
  end
  if opts.decide then
    decider = opts.decide
  end
end

function M.is_open(id)
  local view = views[id]
  return view ~= nil and vim.api.nvim_tabpage_is_valid(view.tab)
end

--- Buffers for an open (or recently closed) approval.  Exposed for inspection.
function M.buffers(id)
  local view = views[id]
  return view and view.bufs or nil
end

local function restore_origin(view)
  local origin_tab, origin_win = view.origin_tab, view.origin_win
  if origin_tab and vim.api.nvim_tabpage_is_valid(origin_tab) then
    pcall(vim.api.nvim_set_current_tabpage, origin_tab)
    if origin_win and vim.api.nvim_win_is_valid(origin_win) then
      local ok, win_tab = pcall(vim.api.nvim_win_get_tabpage, origin_win)
      if ok and win_tab == origin_tab then
        pcall(vim.api.nvim_set_current_win, origin_win)
      end
    end
    return
  end
  -- The origin tab was closed while the diff was open: pick any surviving tab.
  for _, tab in ipairs(vim.api.nvim_list_tabpages()) do
    if tab ~= view.tab and vim.api.nvim_tabpage_is_valid(tab) then
      pcall(vim.api.nvim_set_current_tabpage, tab)
      return
    end
  end
end

function M.close(id)
  local view = views[id]
  if not view then
    return
  end
  views[id] = nil

  local diff_tab = view.tab
  local on_diff_tab = diff_tab and vim.api.nvim_tabpage_is_valid(diff_tab)
    and vim.api.nvim_get_current_tabpage() == diff_tab
  if on_diff_tab then
    restore_origin(view)
  end

  -- Always remove the diff tab so repeated approvals cannot accumulate orphans.
  if diff_tab and vim.api.nvim_tabpage_is_valid(diff_tab) then
    local number = vim.api.nvim_tabpage_get_number(diff_tab)
    -- Force: edited approval buffers are ours and must never leave an orphan tab.
    pcall(vim.cmd, ('tabclose! %d'):format(number))
  end

  for _, buf in ipairs(view.bufs) do
    safe.del_buf(buf)
  end
end

local function payload_for(id, decision, view)
  local request = requests[id] or (view and view.params) or {}
  local payload = {
    approval_id = id,
    decision = decision,
    shown_hash = (view and view.hash) or request.hash or request.shown_hash,
  }
  if request.tab ~= nil then
    payload.tab = request.tab
  end
  if decision == 'AllowEdited' then
    local bufs = view and view.bufs
    local new_buf = bufs and bufs[2]
    if new_buf and vim.api.nvim_buf_is_valid(new_buf) then
      payload.content = table.concat(vim.api.nvim_buf_get_lines(new_buf, 0, -1, false), '\n')
    else
      payload.content = request.new or request.content or ''
    end
  end
  return payload
end

local DECISIONS = {
  AllowOnce = true,
  AllowSession = true,
  AllowEdited = true,
  Deny = true,
}

function M.decide(id, decision)
  if not DECISIONS[decision] then
    return false
  end
  local view = views[id]
  local request = requests[id]
  if not view and not request then
    return false
  end
  local payload = payload_for(id, decision, view)
  local function done(err)
    if err then
      notify(err.message or tostring(err))
      -- -32001: the id is gone for good. Anything else can be retried.
      if err.code ~= -32001 then
        return
      end
    end
    requests[id] = nil
    M.close(id)
  end

  if decider then
    decider(payload, done)
    return true
  end

  -- Backward-compatible path for the pre-native bridge.
  local name = decision == 'Deny' and 'reject' or 'approve'
  local args = { approval_id = id }
  if decision == 'AllowSession' then
    args.scope = 'session'
  elseif decision == 'AllowOnce' then
    args.scope = 'once'
  elseif decision == 'AllowEdited' then
    args.scope = 'edited'
    args.content = payload.content
  end
  action(name, args, done)
  return true
end

local function make_buf(id, side, text, filetype, editable)
  local buf = vim.api.nvim_create_buf(false, true)
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'wipe')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'undolevels', -1)
  safe.set_bo(buf, 'modeline', false)
  safe.set_lines(buf, 0, -1, vim.split(safe.str(text), '\n', { plain = true }))
  safe.set_bo(buf, 'modifiable', editable and true or false)
  vim.api.nvim_buf_set_name(buf, ('mh-diff://%s/%s'):format(id, side))
  if type(filetype) == 'string' and filetype ~= '' then
    safe.set_bo(buf, 'filetype', filetype)
  end
  local function map(lhs, fn, desc)
    vim.keymap.set('n', lhs, fn, { buffer = buf, nowait = true, silent = true, desc = desc })
  end
  -- Approvals are intentionally available in normal mode of either side.
  map('a', function()
    M.decide(id, 'AllowOnce')
  end, 'allow once')
  map('s', function()
    M.decide(id, 'AllowSession')
  end, 'allow for session')
  map('e', function()
    M.decide(id, 'AllowEdited')
  end, 'allow edited content')
  map('r', function()
    M.decide(id, 'Deny')
  end, 'deny')
  map('q', function()
    M.close(id)
  end, 'close (stays pending)')
  return buf
end

local function titlebar(params)
  local keys = '[a]llow [s]ession [e]dited [r]deny [q]close'
  local path = tostring(params.path or 'approval')
  return (path:gsub('%%', '%%%%'):gsub('%c', ' ')) .. '   ' .. keys
end

local function show(params)
  local id = params.approval_id
  if M.is_open(id) then
    vim.api.nvim_set_current_tabpage(views[id].tab)
    return
  end
  M.close(id)

  -- Record this before tabnew(): it is the only reliable way back.
  local origin_tab = vim.api.nvim_get_current_tabpage()
  local origin_win = vim.api.nvim_get_current_win()

  local old = make_buf(id, 'old', params.old, params.filetype, false)
  local new = make_buf(id, 'new', params.new, params.filetype, true)
  vim.cmd.tabnew()
  local placeholder = vim.api.nvim_get_current_buf()
  safe.set_bo(placeholder, 'bufhidden', 'wipe')
  vim.api.nvim_win_set_buf(0, old)
  vim.cmd.diffthis()
  local right = vim.api.nvim_open_win(new, true, { split = 'right', win = 0 })
  vim.cmd.diffthis()
  local bar = titlebar(params)
  safe.set_wo(right, 'winbar', bar)
  safe.set_wo(vim.api.nvim_get_current_win(), 'winbar', bar)
  views[id] = {
    tab = vim.api.nvim_get_current_tabpage(),
    origin_tab = origin_tab,
    origin_win = origin_win,
    bufs = { old, new },
    placeholder = placeholder,
    hash = params.hash or params.shown_hash,
    params = params,
  }
end

function M.open(params)
  params = safe.tbl(params)
  if type(params.diff) == 'table' then
    local diff = params.diff
    params.old = params.old or diff.old
    params.new = params.new or diff.new
    params.hash = params.hash or diff.hash
    params.path = params.path or diff.path
  end
  local id = params.approval_id or params.id
  if not id then
    notify('approval request has no id')
    return false
  end
  params.approval_id = id
  requests[id] = params
  -- Unlike the legacy UI this must never refuse just because the user is
  -- typing in insert mode; the diff tab simply becomes the active tab.
  show(params)
  return true
end

function M.reopen(id)
  if not requests[id] then
    return false
  end
  show(requests[id])
  return true
end

--- Approval disappeared (resolved elsewhere): forget it without sending a decision.
function M.resolve(id)
  requests[id] = nil
  M.close(id)
end

return M
