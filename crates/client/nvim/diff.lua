-- Native diffthis approval view. Rust alone decides whether an approval id is valid.
local M = {}

local requests, views = {}, {}
local action = function() end

function M.setup(opts)
  action = opts.action
end

function M.is_open(id)
  local view = views[id]
  return view ~= nil and vim.api.nvim_tabpage_is_valid(view.tab)
end

function M.close(id)
  local view = views[id]
  views[id] = nil
  if not view then
    return
  end
  for _, buf in ipairs(view.bufs) do
    if vim.api.nvim_buf_is_valid(buf) then
      pcall(vim.api.nvim_buf_delete, buf, { force = true })
    end
  end
end

local function decide(id, name, args)
  action(name, args, function(err)
    if err then
      vim.notify(err.message, vim.log.levels.ERROR)
      -- -32001: the id is gone for good. Anything else can be retried.
      if err.code ~= -32001 then
        return
      end
    end
    requests[id] = nil
    M.close(id)
  end)
end

local function make_buf(id, side, text, filetype)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(text or '', '\n', { plain = true }))
  vim.bo[buf].modifiable = false
  vim.api.nvim_buf_set_name(buf, ('mh-diff://%s/%s'):format(id, side))
  if filetype and filetype ~= '' then
    vim.bo[buf].filetype = filetype
  end
  local function map(lhs, fn, desc)
    vim.keymap.set('n', lhs, fn, { buffer = buf, nowait = true, silent = true, desc = desc })
  end
  map('a', function()
    decide(id, 'approve', { approval_id = id, scope = 'once' })
  end, 'approve once')
  map('s', function()
    decide(id, 'approve', { approval_id = id, scope = 'session' })
  end, 'approve for session')
  map('r', function()
    decide(id, 'reject', { approval_id = id })
  end, 'reject')
  map('q', function()
    M.close(id)
  end, 'close (stays pending)')
  return buf
end

local function show(params)
  local id = params.approval_id
  if M.is_open(id) then
    vim.api.nvim_set_current_tabpage(views[id].tab)
    return
  end
  M.close(id)
  local old = make_buf(id, 'old', params.old, params.filetype)
  local new = make_buf(id, 'new', params.new, params.filetype)
  vim.cmd.tabnew()
  local placeholder = vim.api.nvim_get_current_buf()
  vim.bo[placeholder].bufhidden = 'wipe'
  vim.api.nvim_win_set_buf(0, old)
  vim.cmd.diffthis()
  local right = vim.api.nvim_open_win(new, true, { split = 'right', win = 0 })
  vim.cmd.diffthis()
  local title = (params.path or ''):gsub('%%', '%%%%'):gsub('%c', ' ')
  vim.wo[right].winbar = title .. '   [a]pprove  [s]ession  [r]eject  [q]close'
  views[id] = { tab = vim.api.nvim_get_current_tabpage(), bufs = { old, new } }
end

function M.open(params)
  requests[params.approval_id] = params
  -- Do not yank the user out of a terminal or prompt mid-typing.
  if vim.api.nvim_get_mode().mode ~= 'n' then
    vim.notify('approval pending: ' .. (params.path or '') .. ' (<leader>a)', vim.log.levels.WARN)
    return
  end
  show(params)
end

function M.reopen(id)
  if not requests[id] then
    return false
  end
  show(requests[id])
  return true
end

return M
