-- mini-harness Neovim UI: isolated configuration (loaded with `--clean -u`).
local dir = vim.fs.dirname(debug.getinfo(1, 'S').source:sub(2))

local function load(name)
  local mod = dofile(dir .. '/' .. name .. '.lua')
  package.loaded['mh.' .. name] = mod
  return mod
end

vim.o.exrc = false
vim.o.modeline = false
vim.o.swapfile = false
vim.o.shadafile = 'NONE'
vim.o.hidden = true
vim.o.number = false
vim.o.wrap = true
vim.o.linebreak = true
vim.o.laststatus = 3
vim.o.splitbelow = true
vim.o.splitright = true
vim.g.mapleader = ' '

for group, link in pairs({
  MhUser = 'Title',
  MhAssistant = 'Function',
  MhTool = 'Special',
  MhOk = 'DiagnosticOk',
  MhWarn = 'DiagnosticWarn',
  MhErr = 'DiagnosticError',
  MhDim = 'Comment',
}) do
  vim.api.nvim_set_hl(0, group, { link = link, default = true })
end

local panels = load('panels')
local diff = load('diff')
local rpc = load('rpc')

local function map(lhs, fn, desc, opts)
  vim.keymap.set('n', lhs, fn, vim.tbl_extend('force', { desc = desc, silent = true }, opts or {}))
end

local function action(name, args, cb)
  rpc.action(name, args, cb)
end

local function toggle(name)
  return function()
    panels.toggle(name)
    if name ~= 'chat' and name ~= 'term' and panels.visible(name) then
      action('refresh', { panel = name })
    end
  end
end

local function send_prompt()
  vim.ui.input({ prompt = 'prompt> ' }, function(text)
    if text and vim.trim(text) ~= '' then
      action('send_prompt', { session_id = rpc.session_id, text = text })
    end
  end)
end

-- First word of the current line, unless it is a `#` header.
local function current_item()
  local word = vim.api.nvim_get_current_line():match('^(%S+)')
  if word and word:sub(1, 1) ~= '#' then
    return word
  end
end

local function worker_action(name, op)
  return function()
    local id = current_item()
    if not id then
      vim.notify('put the cursor on a worker line', vim.log.levels.WARN)
      return
    end
    action(name, { worker_id = id, op = op })
  end
end

map('<leader>c', toggle('chat'), 'chat panel')
map('<leader>w', toggle('workers'), 'workers panel')
map('<leader>a', toggle('approvals'), 'approvals panel')
map('<leader>s', toggle('settings'), 'settings panel')
map('<leader>l', toggle('logs'), 'logs panel')
map('<leader>t', toggle('term'), 'terminal panel')
map('<leader>p', send_prompt, 'send prompt')
map('<leader>x', function()
  action('cancel', { session_id = rpc.session_id })
end, 'cancel turn')
map('<leader>r', function()
  action('refresh', {})
end, 'refresh panels')
map('<leader>m', function()
  vim.ui.input({ prompt = 'model> ' }, function(model)
    if model and model ~= '' then
      action('switch_model', { session_id = rpc.session_id, model = vim.trim(model) })
    end
  end)
end, 'switch model')
map('<leader>M', function()
  vim.ui.select({ 'plan', 'auto-read', 'ask', 'auto-all' }, { prompt = 'permission mode' }, function(mode)
    if mode then
      action('switch_mode', { session_id = rpc.session_id, mode = mode })
    end
  end)
end, 'switch permission mode')

panels.on_create(function(name, buf)
  local opts = { buffer = buf }
  if name == 'chat' then
    map('<CR>', send_prompt, 'send prompt', opts)
    map('i', send_prompt, 'send prompt', opts)
  elseif name == 'workers' then
    local shell = worker_action('open_shell')
    map('<CR>', shell, 'open shell', opts)
    map('t', shell, 'open shell', opts)
    map('d', worker_action('worker_control', 'drain'), 'drain', opts)
    map('p', worker_action('worker_control', 'pause'), 'pause', opts)
    map('r', worker_action('worker_control', 'resume'), 'resume', opts)
    map('R', worker_action('worker_control', 'restart'), 'restart', opts)
  elseif name == 'approvals' then
    map('<CR>', function()
      local id = current_item()
      if id and not diff.reopen(id) then
        vim.notify('no diff for ' .. id, vim.log.levels.WARN)
      end
    end, 'open diff', opts)
  end
end)

panels.setup({
  on_gap = function(name)
    action('refresh', { panel = name })
  end,
})
diff.setup({ action = action })

_G.mini_harness = { panels = panels, diff = diff, rpc = rpc }

vim.api.nvim_create_autocmd('VimEnter', {
  once = true,
  callback = function()
    panels.show('chat')
    if vim.env.MINI_HARNESS_NO_BRIDGE then
      return
    end
    local bin = vim.env.MINI_HARNESS_BIN
    if not bin or bin == '' then
      vim.notify('MINI_HARNESS_BIN is not set; start the UI with `mini_harness ui`', vim.log.levels.ERROR)
      return
    end
    local ok, args = pcall(vim.json.decode, vim.env.MINI_HARNESS_BRIDGE_ARGS or '[]')
    rpc.start({
      bin = bin,
      args = ok and args or {},
      handlers = {
        ['view/patch'] = panels.apply,
        ['view/toast'] = panels.toast,
        ['view/open_diff'] = diff.open,
        ['view/open_term'] = panels.open_term,
      },
      on_ready = function(result)
        panels.harness_bin = result.harness_bin
      end,
    })
  end,
})

vim.api.nvim_create_autocmd('VimLeavePre', {
  callback = function()
    rpc.stop()
  end,
})
