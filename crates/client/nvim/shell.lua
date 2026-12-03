-- Interactive /shell split backed by nvim_open_term for the Neovim UI.
--
-- Keystrokes are forwarded to the Rust PtyRelay as shell/input and sanitized
-- bytes come back as shell/output. There is no local process or job here.
local M = {}

local states = {}
local config = { request = nil, workspace_root = nil }

local B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'
local B64_MAP = {}
for i = 1, #B64 do
  B64_MAP[B64:sub(i, i)] = i - 1
end

function M.base64_encode(data)
  data = data or ''
  local out = {}
  for i = 1, #data, 3 do
    local a, b, c = data:byte(i, i + 2)
    a, b, c = a or 0, b or 0, c or 0
    local n = a * 65536 + b * 256 + c
    local rem = #data - i + 1
    local i1 = math.floor(n / 262144) % 64
    local i2 = math.floor(n / 4096) % 64
    local i3 = math.floor(n / 64) % 64
    local i4 = n % 64
    out[#out + 1] = B64:sub(i1 + 1, i1 + 1)
    out[#out + 1] = B64:sub(i2 + 1, i2 + 1)
    out[#out + 1] = rem >= 2 and B64:sub(i3 + 1, i3 + 1) or '='
    out[#out + 1] = rem >= 3 and B64:sub(i4 + 1, i4 + 1) or '='
  end
  return table.concat(out)
end

function M.base64_decode(data)
  if type(data) ~= 'string' then
    return ''
  end
  data = data:gsub('%s', ''):gsub('-', '+'):gsub('_', '/')
  local out = {}
  for i = 1, #data, 4 do
    local c1, c2 = data:sub(i, i), data:sub(i + 1, i + 1)
    local c3, c4 = data:sub(i + 2, i + 2), data:sub(i + 3, i + 3)
    local n1, n2 = B64_MAP[c1], B64_MAP[c2]
    if not n1 or not n2 then
      break
    end
    local n3 = B64_MAP[c3] or 0
    local n4 = B64_MAP[c4] or 0
    local n = n1 * 262144 + n2 * 4096 + n3 * 64 + n4
    out[#out + 1] = string.char(math.floor(n / 65536) % 256)
    if c3 ~= '=' and c3 ~= '' then
      out[#out + 1] = string.char(math.floor(n / 256) % 256)
    end
    if c4 ~= '=' and c4 ~= '' then
      out[#out + 1] = string.char(n % 256)
    end
  end
  return table.concat(out)
end

local function notify(msg, level)
  vim.notify('mini-harness: ' .. msg, level or vim.log.levels.WARN)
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
  return nil
end

local function resolve(params, st)
  -- The bridge names the shell by id; never write another shell's output here.
  if params and params.id then
    for _, candidate in pairs(states) do
      if candidate.id == params.id then
        return candidate
      end
    end
    if st and st.id then
      return nil
    end
  end
  if st then
    return st
  end
  if params and params.tab and states[params.tab] then
    return states[params.tab]
  end
  for _, candidate in pairs(states) do
    if not candidate.exited then
      return candidate
    end
  end
end

function M.open(params, tab)
  params = params or {}
  tab = tab or vim.api.nvim_get_current_tabpage()
  M.close(states[tab])

  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].modeline = false
  vim.bo[buf].filetype = 'mh_shell'
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://t%d/shell'):format(tab))

  if params.win and vim.api.nvim_win_is_valid(params.win) then
    vim.api.nvim_win_set_buf(params.win, buf)
  else
    vim.cmd('botright split')
    vim.api.nvim_win_set_buf(0, buf)
  end
  local win = vim.fn.bufwinid(buf)
  local height = math.max(4, math.min(vim.o.lines - 2, params.height or math.floor(vim.o.lines / 3)))
  pcall(vim.api.nvim_win_set_height, win, height)

  local st = {
    id = params.id,
    tab = tab,
    buf = buf,
    win = win,
    chan = nil,
    exited = false,
    title = params.title or 'shell',
  }
  local ok, chan = pcall(vim.api.nvim_open_term, buf, {
    on_input = function(_, _, _, data)
      M.on_input(st, data)
    end,
  })
  if ok then
    st.chan = chan
  else
    notify('cannot open shell terminal: ' .. tostring(chan), vim.log.levels.ERROR)
  end
  states[tab] = st
  pcall(function()
    vim.wo[win].winbar = st.title
  end)
  M.resize(st)
  pcall(vim.cmd, 'startinsert')
  return st
end

function M.on_input(st, data)
  if not st or st.exited then
    return
  end
  if config.request then
    pcall(config.request, 'shell/input', { id = st.id, b64 = M.base64_encode(data or '') })
  end
end

function M.on_output(params, st)
  st = resolve(params, st)
  if not st or st.exited then
    return false
  end
  params = params or {}
  local data = params.data or params.b64 or params.bytes or params.chunk or ''
  local bytes = M.base64_decode(data)
  if bytes ~= '' and st.chan then
    pcall(vim.api.nvim_chan_send, st.chan, bytes)
  end
  return true
end

function M.on_exit(params, st)
  st = resolve(params, st)
  if not st then
    return false
  end
  params = params or {}
  st.exited = true
  local code = params.code or params.exit_code or params.status or 0
  local text = ('\r\n[process exited %s]\r\n'):format(tostring(code))
  if st.chan then
    pcall(vim.api.nvim_chan_send, st.chan, text)
  end
  return true
end

function M.resize(st)
  st = resolve(nil, st)
  if not st or st.exited or not st.win or not vim.api.nvim_win_is_valid(st.win) then
    return
  end
  if config.request then
    pcall(config.request, 'shell/resize', {
      id = st.id,
      cols = vim.api.nvim_win_get_width(st.win),
      rows = vim.api.nvim_win_get_height(st.win),
    })
  end
end

function M.close(st)
  if not st then
    return false
  end
  -- Rust owns the PTY; ask it to tear a live one down.
  if not st.exited and st.id and config.request then
    pcall(config.request, 'shell/close', { id = st.id })
  end
  states[st.tab] = nil
  if st.chan then
    pcall(vim.fn.chanclose, st.chan)
  end
  if st.win and vim.api.nvim_win_is_valid(st.win) then
    pcall(vim.api.nvim_win_close, st.win, true)
  end
  if st.buf and vim.api.nvim_buf_is_valid(st.buf) then
    pcall(vim.api.nvim_buf_delete, st.buf, { force = true })
  end
  return true
end

function M.setup(opts)
  opts = opts or {}
  config.request = opts.request or config.request
  config.workspace_root = opts.workspace_root or config.workspace_root
end

function M.get(tab)
  local st = get_state(tab or vim.api.nvim_get_current_tabpage(), true)
  if st and vim.api.nvim_buf_is_valid(st.buf) then
    return st.buf
  end
  return nil
end

function M.state(tab)
  return states[tab or vim.api.nvim_get_current_tabpage()]
end

vim.api.nvim_create_autocmd('WinResized', {
  callback = function()
    for _, st in pairs(states) do
      M.resize(st)
    end
  end,
  desc = 'mini-harness shell resize',
})

return M
