-- Hidden panel buffers, patch application and terminal windows.
local M = {}

local safe = package.loaded['mh.safe']
if not safe then
  safe = dofile(vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2)) .. '/safe.lua')
  package.loaded['mh.safe'] = safe
end

local NAMES = {
  chat = true,
  workers = true,
  servers = true,
  approvals = true,
  recordings = true,
  debug = true,
  settings = true,
  tokens = true,
  connections = true,
  audit = true,
  logs = true,
  term = true,
}

local bufs, revs, namespaces = {}, {}, {}
local create_hooks = {}
local on_gap = function() end
M.harness_bin = nil

function M.setup(opts)
  on_gap = opts.on_gap or on_gap
end

function M.on_create(fn)
  table.insert(create_hooks, fn)
end

local function scratch(name)
  local buf = vim.api.nvim_create_buf(false, true)
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'hide')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'undolevels', -1)
  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'filetype', 'mh_' .. name)
  safe.set_bo(buf, 'modifiable', false)
  vim.api.nvim_buf_set_name(buf, 'mh://' .. name .. '/' .. buf)
  return buf
end

function M.get(name)
  assert(NAMES[name], 'unknown panel ' .. tostring(name))
  local buf = bufs[name]
  if buf and vim.api.nvim_buf_is_valid(buf) then
    return buf
  end
  buf = scratch(name)
  bufs[name] = buf
  revs[name] = 0
  namespaces[name] = vim.api.nvim_create_namespace('mh_' .. name)
  for _, hook in ipairs(create_hooks) do
    hook(name, buf)
  end
  return buf
end

function M.rev(name)
  return revs[name] or 0
end

function M.apply(patch)
  patch = safe.tbl(patch)
  if not NAMES[patch.panel] or patch.panel == 'term' or type(patch.rev) ~= 'number' then
    return
  end
  local buf = M.get(patch.panel)
  local last = revs[patch.panel]
  if patch.rev <= last then
    return
  end
  -- A full rewrite (start 0) is always safe; a partial one needs every earlier patch.
  if patch.start ~= 0 and patch.rev ~= last + 1 then
    on_gap(patch.panel)
    return
  end
  revs[patch.panel] = patch.rev

  local follow = {}
  local count = vim.api.nvim_buf_line_count(buf)
  for _, win in ipairs(vim.fn.win_findbuf(buf)) do
    if vim.api.nvim_win_get_cursor(win)[1] >= count then
      table.insert(follow, win)
    end
  end

  local ns = namespaces[patch.panel]
  local marks = patch.extmarks or {}
  if marks.clear then
    vim.api.nvim_buf_clear_namespace(buf, ns, patch.start, -1)
  end
  safe.set_lines(buf, patch.start, patch['end'], patch.lines or {})

  for _, mark in ipairs(marks.marks or {}) do
    pcall(vim.api.nvim_buf_set_extmark, buf, ns, mark.line, mark.col, {
      end_row = mark.end_line,
      end_col = mark.end_col,
      hl_group = mark.hl,
      virt_text = mark.virt_text,
    })
  end

  if patch.panel == 'chat' or patch.panel == 'logs' then
    local new_count = vim.api.nvim_buf_line_count(buf)
    for _, win in ipairs(follow) do
      safe.set_cursor(win, { new_count, 0 })
    end
  end
end

function M.visible(name)
  local buf = bufs[name]
  return buf ~= nil and vim.api.nvim_buf_is_valid(buf) and vim.fn.bufwinid(buf) ~= -1
end

-- Chat takes the current window; other panels open in a split.
function M.show(name)
  local buf = M.get(name)
  local win = vim.fn.bufwinid(buf)
  if win ~= -1 then
    vim.api.nvim_set_current_win(win)
  elseif name == 'chat' then
    vim.api.nvim_win_set_buf(0, buf)
  else
    vim.api.nvim_open_win(buf, true, { split = 'below', win = -1, height = math.max(8, math.floor(vim.o.lines / 3)) })
  end
end

-- Closing a window never deletes its buffer, so scrollback survives.
function M.toggle(name)
  if not M.visible(name) then
    M.show(name)
    return
  end
  local win = vim.fn.bufwinid(bufs[name])
  if #vim.api.nvim_tabpage_list_wins(0) > 1 then
    safe.close_win(win, false)
  elseif name ~= 'chat' then
    vim.api.nvim_win_set_buf(win, M.get('chat'))
  end
end

function M.toast(params)
  params = safe.tbl(params)
  local levels = { info = vim.log.levels.INFO, warn = vim.log.levels.WARN, error = vim.log.levels.ERROR }
  vim.notify(safe.str(params.msg), levels[params.level] or vim.log.levels.INFO)
end

-- Only the harness binary itself may be run, always as an argv list (no shell).
function M.valid_command(cmd)
  if type(cmd) ~= 'table' or not vim.islist(cmd) or not M.harness_bin or cmd[1] ~= M.harness_bin then
    return false
  end
  for _, arg in ipairs(cmd) do
    if type(arg) ~= 'string' then
      return false
    end
  end
  return true
end

function M.open_term(params)
  params = safe.tbl(params)
  if not M.valid_command(params.cmd) then
    vim.notify('refused to run an unexpected terminal command', vim.log.levels.ERROR)
    return
  end
  local old = bufs.term
  if old and vim.api.nvim_buf_is_valid(old) then
    for _, win in ipairs(vim.fn.win_findbuf(old)) do
      safe.close_win(win, false)
    end
  end
  local buf = vim.api.nvim_create_buf(false, true)
  safe.set_bo(buf, 'bufhidden', 'hide')
  safe.set_bo(buf, 'modeline', false)
  bufs.term = buf
  vim.api.nvim_open_win(buf, true, { split = 'below', win = -1, height = math.max(10, math.floor(vim.o.lines / 2)) })
  vim.fn.jobstart(params.cmd, { term = true, cwd = params.cwd })
  vim.b[buf].term_title = params.title
  vim.cmd.startinsert()
end

return M
