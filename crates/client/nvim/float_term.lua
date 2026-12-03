-- Floating scratchpad terminal for the mini-harness Neovim UI.
--
-- Pure Lua, zero external plugins. This is a real Neovim terminal backed by
-- jobstart(term = true) on 0.11+ (termopen on 0.10), not the Rust PtyRelay.
-- Hiding the float only hides its window: the shell, scrollback and any
-- full-screen program running inside it keep running. Reopening shows the
-- exact same live buffer.
local M = {}

local DEFAULT_TITLE = 'Terminal — <C-\\><C-n> normal · <M-t> hide · q/<Esc> hide in normal'
local config = {
  cmd = nil,
  cwd = nil,
  env = nil,
  width = nil,
  height = nil,
  title = nil,
}

local state = {
  buf = nil,
  win = nil,
  job = nil,
  exited = false,
  exit_code = nil,
  opts = nil,
  group = nil,
}

local function merge(opts)
  local out = {}
  for k, v in pairs(config) do
    out[k] = v
  end
  for k, v in pairs(opts or {}) do
    out[k] = v
  end
  return out
end

local function ensure_highlights()
  local ok = pcall(require, 'volt.highlights')
  local active = ok
    and vim.fn.hlexists('ExDarkBg') == 1
    and vim.fn.hlexists('ExDarkBorder') == 1

  local function link(name, volt_group, fallback)
    if vim.fn.hlexists(name) == 0 then
      vim.api.nvim_set_hl(0, name, {
        link = active and volt_group or fallback,
        default = true,
      })
    end
  end

  link('MhPickerNormal', 'ExDarkBg', 'NormalFloat')
  link('MhPickerBorder', 'ExDarkBorder', 'FloatBorder')
  link('MhPickerSelection', 'ExBlack2Bg', 'CursorLine')
end

local function setup_autocmds()
  if state.group then
    return
  end
  state.group = vim.api.nvim_create_augroup('MhFloatTerm', { clear = true })
  vim.api.nvim_create_autocmd('VimResized', {
    group = state.group,
    callback = function()
      if not (state.win and vim.api.nvim_win_is_valid(state.win)) then
        return
      end
      if not (state.buf and vim.api.nvim_buf_is_valid(state.buf)) then
        return
      end
      if vim.api.nvim_win_get_buf(state.win) ~= state.buf then
        return
      end
      M._resize()
    end,
    desc = 'mini-harness float terminal resize',
  })
end

local function dimensions(opts)
  local columns = math.max(1, vim.o.columns)
  local lines = math.max(1, vim.o.lines)
  local width = opts.width or math.min(110, columns - 6)
  local height = opts.height or math.min(30, lines - 6)
  width = math.min(math.max(10, width), math.max(1, columns - 2))
  height = math.min(math.max(3, height), math.max(1, lines - 2))
  local row = math.max(0, math.floor((lines - height) / 2) - 1)
  local col = math.max(0, math.floor((columns - width) / 2) - 1)
  return width, height, row, col
end

local function current_title()
  if state.exited then
    return ('[exited %s — q/<Esc> close]'):format(tostring(state.exit_code or 0))
  end
  return (state.opts and state.opts.title) or config.title or DEFAULT_TITLE
end

local function update_title()
  if not (state.win and vim.api.nvim_win_is_valid(state.win)) then
    return
  end
  pcall(vim.api.nvim_win_set_config, state.win, {
    title = ' ' .. current_title() .. ' ',
    title_pos = 'center',
  })
end

local function mark_exited(code)
  if state.exited then
    if state.exit_code == nil and code ~= nil then
      state.exit_code = code
    end
    return
  end
  state.exited = true
  state.exit_code = code
  state.job = nil
  update_title()
end

local function leave_terminal_mode()
  pcall(vim.cmd, 'stopinsert')
  local ok, keys = pcall(vim.api.nvim_replace_termcodes, '<C-\\><C-n>', true, false, true)
  if ok then
    pcall(vim.api.nvim_feedkeys, keys, 'n', false)
  end
end

local function hide_from_terminal()
  leave_terminal_mode()
  M.hide()
end

local function set_keymaps(buf)
  local function map(mode, lhs, fn, desc)
    vim.keymap.set(mode, lhs, function()
      if state.buf ~= buf then
        return
      end
      fn()
    end, { buffer = buf, silent = true, nowait = true, desc = desc })
  end

  map('n', 'q', M.hide, 'hide terminal')
  map('n', '<Esc>', M.hide, 'hide terminal')
  map('t', '<M-t>', hide_from_terminal, 'hide terminal')
  map('t', '<C-/>', hide_from_terminal, 'hide terminal')
end

local function wipe_buffer()
  local buf = state.buf
  state.buf = nil
  state.job = nil
  state.exited = false
  state.exit_code = nil
  if buf and vim.api.nvim_buf_is_valid(buf) then
    pcall(vim.api.nvim_buf_delete, buf, { force = true })
  end
end

local function job_command(opts)
  local cmd = opts.cmd
  if type(cmd) == 'function' then
    cmd = cmd()
  end
  if type(cmd) == 'string' then
    if cmd == '' then
      cmd = nil
    else
      cmd = vim.split(cmd, '%s+', { trimempty = true })
    end
  end
  if type(cmd) == 'table' and #cmd > 0 then
    return cmd
  end
  local shell = vim.o.shell
  if type(shell) ~= 'string' or shell == '' then
    shell = vim.fn.has('win32') == 1 and 'cmd.exe' or '/bin/sh'
  end
  return { shell }
end

local function start_job(buf, opts)
  local cmd = job_command(opts)
  local job_opts = {
    on_exit = function(_, code)
      if state.buf ~= buf then
        return
      end
      mark_exited(code)
    end,
  }
  local cwd = opts.cwd or config.cwd
  if type(cwd) == 'string' and cwd ~= '' then
    job_opts.cwd = cwd
  end
  local env = opts.env or config.env
  if type(env) == 'table' then
    job_opts.env = env
  end

  local ok, job
  if vim.fn.has('nvim-0.11') == 1 then
    job_opts.term = true
    ok, job = pcall(vim.api.nvim_buf_call, buf, function()
      return vim.fn.jobstart(cmd, job_opts)
    end)
  else
    ok, job = pcall(vim.api.nvim_buf_call, buf, function()
      return vim.fn.termopen(cmd, job_opts)
    end)
  end

  if not ok or type(job) ~= 'number' or job <= 0 then
    return nil, ok and 'job start failed' or job
  end
  state.job = job
  state.exited = false
  state.exit_code = nil
  return job
end

local function ensure_buffer(opts)
  local buf = state.buf
  if buf and vim.api.nvim_buf_is_valid(buf) then
    if state.exited then
      wipe_buffer()
      buf = nil
    elseif state.job and M.is_alive() then
      return buf
    else
      -- A terminal buffer without a live process is stale.
      wipe_buffer()
      buf = nil
    end
  else
    state.buf = nil
  end

  buf = vim.api.nvim_create_buf(false, true)
  state.buf = buf
  state.exited = false
  state.exit_code = nil
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].modeline = false
  pcall(vim.api.nvim_buf_set_name, buf, 'mh://float-term')
  set_keymaps(buf)

  vim.api.nvim_create_autocmd('TermClose', {
    buffer = buf,
    once = true,
    callback = function()
      if state.buf ~= buf then
        return
      end
      local status = vim.v.event and vim.v.event.status
      mark_exited(status)
    end,
    desc = 'mini-harness float terminal exit',
  })

  local job, err = start_job(buf, opts)
  if not job then
    wipe_buffer()
    vim.notify('mini-harness: cannot start terminal: ' .. tostring(err), vim.log.levels.ERROR)
    return nil
  end

  -- TermOpen sets buftype=terminal; keep the buffer hidden when unwound.
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  return buf
end

function M.setup(opts)
  opts = opts or {}
  for k, v in pairs(opts) do
    config[k] = v
  end
  ensure_highlights()
  setup_autocmds()
  return M
end

function M.buf()
  if state.buf and vim.api.nvim_buf_is_valid(state.buf) then
    return state.buf
  end
  return nil
end

function M.is_alive()
  if not state.buf or not vim.api.nvim_buf_is_valid(state.buf) then
    return false
  end
  if state.exited or not state.job then
    return false
  end
  local ok, result = pcall(vim.fn.jobwait, { state.job }, 0)
  return ok and type(result) == 'table' and result[1] == -1
end

function M.is_open()
  return state.win ~= nil and vim.api.nvim_win_is_valid(state.win)
end

function M.open(opts)
  opts = merge(opts)
  ensure_highlights()
  setup_autocmds()

  if M.is_open() then
    pcall(vim.api.nvim_set_current_win, state.win)
    if M.is_alive() then
      pcall(vim.cmd, 'startinsert')
    end
    return state.win, state.buf
  end

  state.win = nil
  state.opts = opts
  local buf = ensure_buffer(opts)
  if not buf then
    return nil
  end

  local width, height, row, col = dimensions(opts)
  local win = vim.api.nvim_open_win(buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' ' .. current_title() .. ' ',
    title_pos = 'center',
    width = width,
    height = height,
    row = row,
    col = col,
  })
  state.win = win
  vim.w[win].mh_float_term = true
  vim.wo[win].winhl = 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder'
  vim.wo[win].wrap = false
  vim.wo[win].number = false
  vim.wo[win].relativenumber = false
  vim.wo[win].cursorline = false
  vim.wo[win].signcolumn = 'no'
  vim.wo[win].foldcolumn = '0'
  update_title()
  if M.is_alive() then
    pcall(vim.cmd, 'startinsert')
  end
  return win, buf
end

function M.hide()
  if not (state.win and vim.api.nvim_win_is_valid(state.win)) then
    state.win = nil
    if state.exited then
      wipe_buffer()
    end
    return false
  end
  leave_terminal_mode()
  local ok = pcall(vim.api.nvim_win_hide, state.win)
  if not ok then
    pcall(vim.api.nvim_win_close, state.win, true)
  end
  state.win = nil
  if state.exited then
    wipe_buffer()
  end
  return true
end

function M.toggle(opts)
  if M.is_open() then
    -- A float left open on another tabpage moves here instead of just hiding.
    local here = vim.api.nvim_win_get_tabpage(state.win) == vim.api.nvim_get_current_tabpage()
    M.hide()
    if here then
      return false
    end
  end
  M.open(opts)
  return M.is_open()
end

function M.close_and_kill()
  leave_terminal_mode()
  local job = state.job
  state.job = nil
  if job then
    pcall(vim.fn.jobstop, job)
  end
  if state.win and vim.api.nvim_win_is_valid(state.win) then
    pcall(vim.api.nvim_win_hide, state.win)
  end
  state.win = nil
  wipe_buffer()
end

function M._resize()
  if not (state.win and vim.api.nvim_win_is_valid(state.win)) then
    return
  end
  local opts = state.opts or {}
  local width, height, row, col = dimensions(opts)
  pcall(vim.api.nvim_win_set_config, state.win, {
    relative = 'editor',
    width = width,
    height = height,
    row = row,
    col = col,
    title = ' ' .. current_title() .. ' ',
    title_pos = 'center',
  })
end

ensure_highlights()
setup_autocmds()

return M
