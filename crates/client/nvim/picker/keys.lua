-- Picker keymaps. `picker` is the public module table, so every action goes
-- through the same functions callers and tests use.
local mh_root = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p')))
local safe = package.loaded['mh.safe'] or dofile(mh_root .. '/safe.lua')
package.loaded['mh.safe'] = safe

local M = {}

local function mouse_position(expected_win)
  local ok, pos = pcall(vim.fn.getmousepos)
  if not ok or type(pos) ~= 'table' then
    pos = {}
  end
  local line, column = tonumber(pos.line), tonumber(pos.column)
  local winid = tonumber(pos.winid)
  -- Synthetic input (and some GUIs) can report no/stale mouse position; fall
  -- back to the event's cursor so the mapping still behaves sensibly.
  if not line or line < 1
    or not column or column < 1
    or (expected_win and winid ~= expected_win) then
    pos.line = vim.fn.line('.')
    pos.column = vim.fn.col('.')
    pos.winid = expected_win or vim.api.nvim_get_current_win()
  end
  return pos
end

local function on_header(p)
  local entry = p.full[p.index]
  return entry ~= nil and entry.header and entry.focusable
end

--- `features` = { reasoning = bool, accounts = bool }.
function M.setup(p, picker, features)
  local function map(buf, lhs, fn, desc)
    vim.keymap.set('n', lhs, safe.wrap(function()
      if not p.closed then
        fn()
      end
    end, 'picker ' .. desc), { buffer = buf, silent = true, nowait = true, desc = desc })
  end
  local function list(lhs, fn, desc)
    map(p.list_buf, lhs, fn, desc)
  end

  list('<CR>', function()
    picker.select(p)
  end, 'select')
  for _, lhs in ipairs({ '<Esc>', 'q' }) do
    list(lhs, function()
      picker.cancel(p)
    end, 'cancel')
  end
  for _, lhs in ipairs({ '<C-n>', '<Down>', 'j' }) do
    list(lhs, function()
      picker.navigate(p, 1)
    end, 'next')
  end
  for _, lhs in ipairs({ '<C-p>', '<Up>', 'k' }) do
    list(lhs, function()
      picker.navigate(p, -1)
    end, 'previous')
  end
  list('gg', function()
    picker.jump(p, 1)
  end, 'first')
  list('G', function()
    picker.jump(p, -1)
  end, 'last')
  list('<C-d>', function()
    picker.page(p, 1)
  end, 'page down')
  list('<C-u>', function()
    picker.page(p, -1)
  end, 'page up')
  list('<LeftMouse>', function()
    picker.click(p, mouse_position(p.list_win).line, 1)
  end, 'select row')
  list('<2-LeftMouse>', function()
    picker.click(p, mouse_position(p.list_win).line, 2)
  end, 'select and confirm row')

  -- Left/Right act on the account on a backend header, else on reasoning.
  if features.reasoning or features.accounts then
    local function horizontal(step)
      return function()
        if on_header(p) then
          picker.cycle_account(p, step)
        else
          picker.cycle_reasoning(p, step)
        end
      end
    end
    for _, lhs in ipairs({ '<Left>', 'h' }) do
      list(lhs, horizontal(-1), 'previous reasoning level or account')
    end
    for _, lhs in ipairs({ '<Right>', 'l' }) do
      list(lhs, horizontal(1), 'next reasoning level or account')
    end
  end
  if features.reasoning then
    map(p.preview_buf, '<LeftMouse>', function()
      local pos = mouse_position(p.preview_win)
      picker.click_reasoning(p, pos.line, pos.column)
    end, 'select reasoning level')
  end
  if features.accounts then
    list('a', function()
      picker.choose_account(p)
    end, 'pick account')
    list('<Tab>', function()
      picker.toggle_fold(p)
    end, 'fold backend')
    if p.opts.on_refresh_accounts then
      list('r', function()
        picker.refresh_accounts(p)
      end, 'refresh quota')
    end
  end
  if p.opts.on_switch_backend then
    list('<C-b>', function()
      picker.switch_backend(p)
    end, 'switch backend')
  end
end

return M
