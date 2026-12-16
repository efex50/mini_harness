-- Zero-plugin headless test runner for the native Neovim UI modules.
--
--   nvim --headless -u NONE -l crates/client/nvim/tests/run.lua
local this = debug.getinfo(1, 'S').source:sub(2)
local tests_dir = vim.fs.dirname(this)
local root = vim.fs.dirname(tests_dir)

-- The UI log must never touch the real user's state directory.
local state_home = vim.fn.tempname()
vim.fn.mkdir(state_home, 'p')
vim.env.XDG_STATE_HOME = state_home

local function load(name)
  local path = root .. '/' .. name .. '.lua'
  local chunk = assert(loadfile(path), 'missing module: ' .. path)
  local mod = chunk()
  package.loaded['mh.' .. name] = mod
  return mod
end

local logger = load('logger')
local chat = load('chat')
local prompt = load('prompt')
local picker = load('picker')
local debug_log = load('debug')
local cast = load('cast')
local shell = load('shell')
local sidebar = load('sidebar')
local health = load('health')
local rpc = load('rpc')
local diff = load('diff')
local store = load('store')

local total, failed = 0, 0

local function test(name, fn)
  total = total + 1
  local ok, err = xpcall(fn, debug.traceback)
  if ok then
    print('ok   ' .. name)
  else
    failed = failed + 1
    print('FAIL ' .. name)
    print(err)
  end
end

local function eq(actual, expected, message)
  if not vim.deep_equal(actual, expected) then
    error((message or 'values differ') .. '\nexpected: ' .. vim.inspect(expected) .. '\nactual:   ' .. vim.inspect(actual), 2)
  end
end

local function ok(value, message)
  if not value then
    error(message or 'expected a truthy value', 2)
  end
end

local function find(haystack, needle)
  return haystack:find(needle, 1, true) ~= nil
end

local function buffer_text(buf)
  return table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n')
end

local function press(keys)
  vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes(keys, true, false, true), 'xt', false)
end

test('chat: block append uses O(1) deltas', function()
  local tab = vim.api.nvim_get_current_tabpage()
  chat.clear(tab)
  chat.begin_block('b1', { kind = 'assistant', model = 'sonnet', time = '12:03', tokens = '1.2k' }, tab)
  ok(chat.append('b1', 'hello\nworld', tab))
  eq(chat.block_text('b1', tab), 'hello\nworld')
  local before = chat.stats(tab).set_lines
  ok(chat.append('b1', '\nmore', tab))
  eq(chat.block_text('b1', tab), 'hello\nworld\nmore')
  eq(chat.stats(tab).set_lines, before, 'append must not rewrite the buffer')
  eq(chat.stats(tab).appends, 2)
end)

test('chat: headers are virt_lines_above', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local buf = chat.get(tab)
  local found = false
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })) do
    local details = mark[4]
    if details.virt_lines and details.virt_lines_above then
      found = true
    end
  end
  ok(found, 'block header virt_lines_above missing')
end)

test('chat: headers stay pinned to the first row of their block while streaming', function()
  local tab = vim.api.nvim_get_current_tabpage()
  chat.clear(tab)
  local buf = chat.get(tab)
  local ns = vim.api.nvim_get_namespaces().mh_chat
  local function mark(id)
    return vim.api.nvim_buf_get_extmark_by_id(buf, ns, id, { details = true })
  end

  chat.begin_block('h1', { kind = 'user', time = '20:42' }, tab)
  chat.append('h1', 'hello\nworld', tab)
  chat.finish('h1', tab)
  chat.begin_block('h2', { kind = 'assistant', time = '20:43' }, tab)
  for i = 1, 5 do
    chat.append('h2', 'line' .. i .. '\n', tab)
  end
  chat.finish('h2', tab)

  local blocks = chat.state(tab).blocks
  local b1, b2 = blocks.h1, blocks.h2
  eq(mark(b1.header_mark)[1], 0)
  eq(mark(b1.start_mark)[1], 0)
  eq(mark(b2.header_mark)[1], mark(b2.start_mark)[1])
  ok(mark(b2.header_mark)[1] < mark(b2.end_mark)[1], 'header slid to the end of its block')
  eq(mark(b1.header_mark)[3].virt_lines[1][1], { '━━ You · 20:42 ━━', 'MhUser' })
  eq(mark(b2.header_mark)[3].virt_lines[1][1], { '━━ Assistant · 20:43 ━━', 'MhAssistant' })

  -- Rewriting a block that has a successor must not move either header.
  local second = mark(b2.start_mark)[1]
  chat.set_text('h1', 'one\ntwo\nthree', tab)
  eq(mark(b1.header_mark)[1], 0)
  eq(mark(b2.header_mark)[1], second + 1)
  eq(mark(b2.header_mark)[1], mark(b2.start_mark)[1])

  chat.clear(tab)
  chat.begin_block('h3', { kind = 'tool', title = 'run ls', time = '20:44' }, tab)
  chat.begin_block('h4', { kind = 'thought', time = '20:45' }, tab)
  chat.begin_block('h5', { kind = 'assistant', model = 'sonnet', time = '20:46' }, tab)
  blocks = chat.state(tab).blocks
  eq(mark(blocks.h3.header_mark)[3].virt_lines[1][1], { '▸ Tool · run ls · 20:44', 'MhTool' })
  eq(mark(blocks.h4.header_mark)[3].virt_lines[1][1], { '▸ Thought · 20:45', 'MhDim' })
  eq(mark(blocks.h5.header_mark)[3].virt_lines[1][1], { '━━ Assistant · sonnet · 20:46 ━━', 'MhAssistant' })

  -- The headers test below expects at least one block to remain.
end)

test('chat: fence healing', function()
  local healed = chat.heal('```lua\nprint(1)', 'assistant')
  ok(healed:match('\n```$') ~= nil, 'unbalanced fence not closed')
  local wrapped = chat.heal('```sh\nls\n```', 'tool')
  eq(wrapped:sub(1, 4), '````')
  eq(wrapped:sub(-4), '````')
end)

test('chat: binary-searched fold ranges', function()
  local tab = vim.api.nvim_get_current_tabpage()
  chat.clear(tab)
  chat.begin_block('tool1', { kind = 'tool' }, tab)
  chat.append('tool1', 'one\ntwo\nthree', tab)
  local ranges = chat.fold_ranges(tab)
  eq(#ranges, 1)
  eq(ranges[1].start, 0)
  eq(ranges[1]['end'], 2)
  eq(chat.foldexpr(1), '>1')
  eq(chat.foldexpr(2), '1')
  eq(chat.foldexpr(4), '0')
  chat.finish('tool1', tab)
  ranges = chat.fold_ranges(tab)
  eq(ranges[1]['end'], 4)
end)

test('chat: strips C0 control characters', function()
  eq(chat.sanitize('a\0b\27[31mc\nd\te'), 'ab[31mc\nd\te')
end)

test('prompt: auto-grow 3 to 12 lines', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local buf = prompt.get(tab)
  vim.api.nvim_win_set_buf(0, buf)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { 'a', 'b' })
  eq(prompt.resize(buf), 3)
  eq(vim.api.nvim_win_get_height(0), 3)
  local lines = {}
  for i = 1, 20 do
    lines[i] = 'line ' .. i
  end
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  eq(prompt.resize(buf), 12)
  eq(vim.api.nvim_win_get_height(0), 12)
end)

test('prompt: local history previous and next', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local buf = prompt.get(tab)
  prompt.apply_history({ snapshot = { 'one', 'two' } }, tab)
  prompt.set_text(buf, 'draft')
  eq(prompt.history_step(-1, buf), 'two')
  eq(prompt.history_step(-1, buf), 'one')
  eq(prompt.history_step(1, buf), 'two')
  eq(prompt.history_step(1, buf), 'draft')
end)

test('prompt: slash completion over catalog', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local buf = prompt.get(tab)
  vim.api.nvim_win_set_buf(0, buf)
  prompt.apply_catalog({
    commands = { 'model', 'mode', 'help' },
    args = { model = { 'sonnet-4', 'opus-4' } },
  })
  prompt.set_text(buf, '/mo')
  eq(prompt.completefunc(1, ''), 0)
  local matches = prompt.completefunc(0, '/mo')
  ok(vim.tbl_contains(matches, '/model'))
  ok(vim.tbl_contains(matches, '/mode'))
  prompt.set_text(buf, '/model so')
  eq(prompt.completefunc(1, ''), 7)
  matches = prompt.completefunc(0, 'so')
  eq(matches, { 'sonnet-4' })
end)

test('prompt: submit callback and history reset', function()
  local buf = prompt.get(vim.api.nvim_get_current_tabpage())
  local sent
  prompt.setup({ on_submit = function(tab, text)
    sent = { tab = tab, text = text }
  end })
  prompt.set_text(buf, 'hello\nworld')
  ok(prompt.submit(buf))
  eq(sent.text, 'hello\nworld')
  eq(prompt.text(buf), '')
end)

test('prompt: stays modifiable after submit and clear', function()
  local buf = prompt.get(vim.api.nvim_get_current_tabpage())
  prompt.set_text(buf, 'first')
  ok(prompt.submit(buf))
  eq(vim.bo[buf].modifiable, true)
  prompt.clear(buf)
  eq(vim.bo[buf].modifiable, true)
end)

test('chat: read-only from creation and after every write', function()
  vim.cmd('tabnew')
  local tab = vim.api.nvim_get_current_tabpage()
  local buf = chat.get(tab)
  eq(vim.bo[buf].modifiable, false)
  eq(vim.bo[buf].readonly, false)
  chat.begin_block('w1', { kind = 'tool' }, tab)
  eq(vim.bo[buf].modifiable, false)
  chat.append('w1', 'text', tab)
  eq(vim.bo[buf].modifiable, false)
  chat.set_text('w1', 'other', tab)
  eq(vim.bo[buf].modifiable, false)
  chat.finish('w1', tab)
  chat.clear(tab)
  eq(vim.bo[buf].modifiable, false)
  vim.cmd('tabclose')
  chat.close(tab)
end)

test('logger: structured JSONL, session_start, ctx, private modes, rotation, fast events', function()
  local previous_state = vim.env.XDG_STATE_HOME
  local previous_override = vim.env.MINI_HARNESS_NVIM_LOG
  vim.env.MINI_HARNESS_NVIM_LOG = nil
  local dir = vim.fn.tempname()
  vim.env.XDG_STATE_HOME = dir
  local path = logger.path()
  eq(path, dir .. '/mini_harness/nvim-ui.jsonl')

  logger.session_start({ custom = 'v1' })
  logger.info('test', 'one')
  logger.warn('test', 'two\nsecond line')
  logger.error('test', 'three')
  logger.debug('test', 'four')
  local lines = vim.fn.readfile(path)
  eq(#lines, 5)

  local stamp = '^%d%d%d%d%-%d%d%-%d%dT%d%d:%d%d:%d%dZ$'
  local records = {}
  for i, line in ipairs(lines) do
    local ok_dec, rec = pcall(vim.json.decode, line)
    ok(ok_dec and type(rec) == 'table', 'line ' .. i .. ' is not valid JSON: ' .. line)
    ok(tostring(rec.ts):match(stamp), 'bad timestamp on line ' .. i)
    records[i] = rec
  end

  eq(records[1].level, 'INFO')
  eq(records[1].mod, 'init')
  eq(records[1].event, 'session_start')
  ok(type(records[1].nvim_version) == 'string' and records[1].nvim_version ~= '')
  ok(type(records[1].columns) == 'number')
  ok(type(records[1].lines) == 'number')
  ok(type(records[1].cwd) == 'string' and records[1].cwd ~= '')
  ok(type(records[1].pid) == 'number')
  eq(records[1].custom, 'v1')

  eq(records[2].level, 'INFO')
  eq(records[2].mod, 'test')
  eq(records[2].msg, 'one')

  eq(records[3].level, 'WARN')
  eq(records[3].mod, 'test')
  eq(records[3].msg, 'two\nsecond line')
  ok(type(records[3].ctx) == 'table', 'WARN record missing ctx')
  ok(type(records[3].ctx.mode) == 'string')
  ok(type(records[3].ctx.tab) == 'number')
  ok(type(records[3].ctx.win) == 'number')
  ok(type(records[3].ctx.buf) == 'number')
  ok(type(records[3].ctx.ft) == 'string')
  ok(type(records[3].ctx.modifiable) == 'boolean')
  ok(type(records[3].ctx.cursor) == 'table' and #records[3].ctx.cursor == 2)

  eq(records[4].level, 'ERROR')
  eq(records[4].mod, 'test')
  eq(records[4].msg, 'three')
  ok(type(records[4].ctx) == 'table', 'ERROR record missing ctx')

  eq(records[5].level, 'DEBUG')
  eq(records[5].mod, 'test')
  eq(records[5].msg, 'four')

  eq(vim.uv.fs_stat(path).mode % 512, 384)
  eq(vim.uv.fs_stat(dir .. '/mini_harness').mode % 512, 448)

  local done, in_fast = false, nil
  local timer = vim.uv.new_timer()
  timer:start(0, 0, function()
    in_fast = vim.in_fast_event()
    logger.info('test', 'from a timer')
    logger.error('test', 'error from timer')
    timer:close()
    done = true
  end)
  ok(vim.wait(1000, function()
    return done
  end))
  eq(in_fast, true)
  local timer_lines = vim.fn.readfile(path)
  local last_rec = vim.json.decode(timer_lines[#timer_lines])
  eq(last_rec.msg, 'error from timer')

  vim.fn.writefile({ string.rep('x', 2 * 1024 * 1024) }, path)
  logger.info('test', 'after rotation')
  ok(vim.uv.fs_stat(path .. '.1'), 'no rotated file')
  local rotated_lines = vim.fn.readfile(path)
  eq(#rotated_lines, 1)
  eq(vim.json.decode(rotated_lines[1]).msg, 'after rotation')

  eq(logger.wrap('test', function(a, b)
    return a + b
  end)(2, 3), 5)
  local crashed = pcall(logger.wrap('boom', function()
    error('kaboom')
  end))
  ok(crashed, 'wrap must swallow errors')
  local after_wrap = vim.fn.readfile(path)
  local wrap_rec = vim.json.decode(after_wrap[#after_wrap])
  eq(wrap_rec.level, 'ERROR')
  eq(wrap_rec.mod, 'boom')
  ok(find(wrap_rec.msg, 'kaboom'), wrap_rec.msg)
  ok(type(wrap_rec.traceback) == 'string' and find(wrap_rec.traceback, 'stack traceback'))
  ok(type(wrap_rec.ctx) == 'table' and type(wrap_rec.ctx.buf) == 'number')

  -- MINI_HARNESS_NVIM_LOG overrides the default path.
  local custom_log = dir .. '/custom/override.jsonl'
  vim.env.MINI_HARNESS_NVIM_LOG = custom_log
  eq(logger.path(), custom_log)
  logger.info('override', 'written to override')
  eq(vim.json.decode(vim.fn.readfile(custom_log)[1]).msg, 'written to override')
  vim.env.MINI_HARNESS_NVIM_LOG = nil

  -- An unusable location must not raise.
  vim.env.XDG_STATE_HOME = path
  ok(pcall(logger.info, 'test', 'nowhere'))
  vim.env.XDG_STATE_HOME = previous_state
  vim.env.MINI_HARNESS_NVIM_LOG = previous_override
  vim.wait(20)
end)

test('picker: fuzzy filter and item cap', function()
  ok(picker.score('abc', 'a_b_c') ~= nil)
  eq(picker.score('abc', 'acb'), nil)
  local items = {}
  for i = 1, 6000 do
    items[i] = { label = 'item ' .. i }
  end
  eq(#picker.filter(items, ''), 5000)
  local ranked = picker.filter({ { label = 'alpha' }, { label = 'alphabet' }, { label = 'beta' } }, 'alp')
  ok(#ranked >= 2)
end)

test('picker: select and cancel callbacks', function()
  local selected, cancelled
  local p = picker.open({
    items = { { label = 'alpha', detail = 'a' }, { label = 'beta', detail = 'b' } },
    on_select = function(item)
      selected = item
    end,
    on_cancel = function()
      cancelled = true
    end,
  })
  ok(not p.closed)
  local item = picker.select(p)
  eq(item.label, 'alpha')
  ok(p.closed)
  eq(selected.label, 'alpha')
  eq(p.result.selected.label, 'alpha')

  local p2 = picker.open({
    items = { { label = 'one' } },
    on_cancel = function()
      cancelled = true
    end,
  })
  picker.cancel(p2)
  ok(cancelled)
  eq(p2.result.cancelled, true)
  vim.wait(20, function()
    return false
  end)
end)

test('picker: preview formats clean readable lines instead of raw JSON', function()
  local p = picker.open({
    items = {
      { id = 'gpt-4o', value = 'gpt-4o', label = 'gpt-4o', description = '' },
      { id = 'sonnet', label = 'Claude Sonnet', description = 'Fast model', active = true },
      { label = 'custom', preview = { 'Custom line 1', 'Custom line 2' } },
    },
  })
  picker.refresh_preview(p)
  local text1 = buffer_text(p.preview_buf)
  ok(find(text1, 'Label: gpt-4o'), text1)
  ok(find(text1, 'ID: gpt-4o'), text1)
  ok(not find(text1, 'Description:'), text1)
  ok(not find(text1, '{'), 'preview leaked raw JSON: ' .. text1)
  ok(not find(text1, '"id"'), 'preview leaked raw JSON: ' .. text1)

  picker.navigate(p, 1)
  picker.refresh_preview(p)
  local text2 = buffer_text(p.preview_buf)
  ok(find(text2, 'Label: Claude Sonnet'), text2)
  ok(find(text2, 'ID: sonnet'), text2)
  ok(find(text2, 'Description: Fast model'), text2)
  ok(find(text2, 'Current: yes'), text2)
  ok(not find(text2, '{'), text2)

  picker.navigate(p, 1)
  picker.refresh_preview(p)
  eq(buffer_text(p.preview_buf), 'Custom line 1\nCustom line 2')

  picker.cancel(p)
  vim.wait(20, function()
    return false
  end)
end)

test('picker: model reasoning selector cycles with Left/Right/h/l, returns "<model> <reasoning>", and <C-b> triggers on_switch_backend', function()
  local picked_item, picked_value, switched
  local p = picker.open({
    title = 'model',
    backend = 'agy',
    current = 'gemini-4-neon',
    current_reasoning = 'medium',
    reasoning_levels = { 'low', 'medium', 'high', 'max' },
    items = {
      { id = 'gemini-4-neon', value = 'gemini-4-neon', label = 'gemini-4-neon', description = 'Flagship' },
      { id = 'gemini-4-hydrogen', value = 'gemini-4-hydrogen', label = 'gemini-4-hydrogen', description = 'Fast' },
    },
    on_switch_backend = function()
      switched = true
    end,
    on_select = function(item, value)
      picked_item = item
      picked_value = value
    end,
  })
  local cfg = vim.api.nvim_win_get_config(p.list_win)
  local title_text = type(cfg.title) == 'table' and cfg.title[1][1] or tostring(cfg.title or '')
  ok(find(title_text, 'model [agy]'), title_text)
  ok(find(title_text, '←→ reasoning'), title_text)
  ok(find(title_text, '<C-b> backend'), title_text)

  local text0 = buffer_text(p.preview_buf)
  ok(find(text0, 'Backend:     agy  (<C-b> to switch)'), text0)
  ok(not find(text0, 'opencode') and not find(text0, 'codex'), text0)
  ok(find(text0, '[medium]'), text0)
  ok(find(text0, 'Current: yes'), text0)

  press('<Right>')
  ok(find(buffer_text(p.preview_buf), '[high]'), buffer_text(p.preview_buf))
  press('l')
  ok(find(buffer_text(p.preview_buf), '[max]'), buffer_text(p.preview_buf))
  press('<Right>')
  ok(find(buffer_text(p.preview_buf), '[low]'), buffer_text(p.preview_buf))
  press('<Left>')
  ok(find(buffer_text(p.preview_buf), '[max]'), buffer_text(p.preview_buf))
  press('h')
  ok(find(buffer_text(p.preview_buf), '[high]'), buffer_text(p.preview_buf))

  press('<Down>')
  press('<CR>')
  ok(p.closed)
  eq(picked_item.id, 'gemini-4-hydrogen')
  eq(picked_value, 'gemini-4-hydrogen high')
  eq(p.result.value, 'gemini-4-hydrogen high')

  local cancelled = false
  local p2 = picker.open({
    title = 'model',
    backend = 'agy',
    reasoning_levels = { 'low', 'high' },
    items = { { id = 'gemini-4-neon', value = 'gemini-4-neon', label = 'gemini-4-neon' } },
    on_cancel = function()
      cancelled = true
    end,
    on_switch_backend = function()
      switched = 'again'
    end,
  })
  press('<C-b>')
  ok(p2.closed)
  eq(p2.result.cancelled, true)
  eq(cancelled, true)
  eq(switched, 'again')
  vim.wait(20, function()
    return false
  end)
end)

test('picker: backend switch hint uses catalog backends without hard-coded names', function()
  local switch = function() end
  local cases = {
    {
      name = 'catalog tables with active backend',
      backend = 'alpha',
      backends = {
        { id = 'alpha', value = 'alpha', description = 'First' },
        { value = 'beta' },
        { value = '' },
        { value = 42 },
        {},
      },
      expected = 'Backend:     alpha  (<C-b> to switch: alpha / beta)',
    },
    {
      name = 'catalog tables without active backend',
      backend = nil,
      backends = {
        { id = 'alpha', value = 'alpha' },
        { value = 'beta' },
        { id = 'ignored-no-value' },
      },
      expected = 'Backend:     (<C-b> to switch: alpha / beta)',
    },
    {
      name = 'string list preserves order and skips invalid entries',
      backend = 'first',
      backends = { 'first', '', 99, 'second' },
      expected = 'Backend:     first  (<C-b> to switch: first / second)',
    },
    {
      name = 'nil backends with active backend',
      backend = 'solo',
      backends = nil,
      expected = 'Backend:     solo  (<C-b> to switch)',
      forbid_defaults = true,
    },
    {
      name = 'empty backends without active backend',
      backend = nil,
      backends = {},
      expected = 'Backend:     (<C-b> to switch)',
      forbid_defaults = true,
    },
    {
      name = 'all-invalid backends fall back cleanly',
      backend = 'solo',
      backends = { '', 1, { value = '' }, { value = true }, {} },
      expected = 'Backend:     solo  (<C-b> to switch)',
      forbid_defaults = true,
    },
  }
  for _, case in ipairs(cases) do
    local p = picker.open({
      title = 'model',
      backend = case.backend,
      backends = case.backends,
      reasoning_levels = { 'low', 'high' },
      items = { { id = 'm1', value = 'm1', label = 'm1' } },
      on_switch_backend = switch,
    })
    local header = picker.format_reasoning_header(p)
    local text = buffer_text(p.preview_buf)
    ok(header and find(header, case.expected), case.name .. ': header=' .. tostring(header))
    ok(find(text, case.expected), case.name .. ': preview=' .. text)
    if case.forbid_defaults then
      for _, name in ipairs({ 'agy', 'claude', 'opencode', 'codex' }) do
        ok(not find(header, name), case.name .. ': unexpected ' .. name .. ' in ' .. header)
      end
    end
    picker.cancel(p)
  end
  vim.wait(20, function()
    return false
  end)
end)

test('picker: click selects item rows and click_reasoning selects a reasoning chip', function()
  local selected
  local p = picker.open({
    title = 'model',
    backend = 'agy',
    current = 'alpha',
    current_reasoning = 'low',
    reasoning_levels = { 'low', 'medium', 'high' },
    items = {
      { id = 'alpha', value = 'alpha', label = 'alpha' },
      { id = 'beta', value = 'beta', label = 'beta' },
    },
    on_select = function(_item, value)
      selected = value
    end,
  })
  eq(p.index, 1)

  -- A single click selects (but does not confirm) the clicked row.
  local entry = picker.click(p, 2, 1)
  ok(entry ~= nil, 'click returned no entry')
  eq(p.index, 2)
  eq(p.full[p.index].item.id, 'beta')
  ok(not p.closed)

  -- Out-of-range rows are ignored.
  eq(picker.click(p, 99, 1), nil)

  -- The reasoning chips live on the preview's `Reasoning:` line.
  picker.refresh_preview(p)
  local lines = vim.api.nvim_buf_get_lines(p.preview_buf, 0, -1, false)
  local row, line
  for i, value in ipairs(lines) do
    if value:find('Reasoning:', 1, true) == 1 then
      row, line = i, value
      break
    end
  end
  ok(row ~= nil, 'preview has no Reasoning line: ' .. table.concat(lines, '\n'))
  local at = line:find('high', 1, true)
  ok(at ~= nil, 'high reasoning chip missing: ' .. line)
  eq(picker.click_reasoning(p, row, at), 'high')
  eq(picker.selected_reasoning(p), 'high')
  ok(find(buffer_text(p.preview_buf), '[high]'), buffer_text(p.preview_buf))

  -- Clicking a non-reasoning line does not change the selection.
  eq(picker.click_reasoning(p, 1, 1), nil)

  -- A double click confirms the row and closes the picker.
  picker.click(p, 1, 2)
  ok(p.closed)
  eq(selected, 'alpha high')
  vim.wait(20, function()
    return false
  end)
end)

test('debug: snapshot, append, gap detection, dropped banner', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local st = debug_log.state(tab)
  debug_log.clear(st)
  local resyncs = 0
  debug_log.setup({
    on_resync = function()
      resyncs = resyncs + 1
    end,
  })
  debug_log.on_snapshot({
    seq = 5,
    records = {
      { seq = 4, level = 'info', target = 'mh', message = 'hello' },
      { seq = 5, level = 'error', target = 'mh::x', message = 'bad' },
    },
  }, tab)
  local text = buffer_text(st.buf)
  ok(find(text, 'hello'))
  ok(find(text, 'bad'))

  debug_log.on_append({
    prev_sent = 5,
    records = { { seq = 6, level = 'warn', target = 'mh', message = 'boom' } },
  }, tab)
  ok(find(buffer_text(st.buf), 'boom'))
  eq(st.last_seq, 6)

  debug_log.on_append({
    prev_sent = 9,
    records = { { seq = 10, level = 'info', target = 'mh', message = 'lost' } },
  }, tab)
  eq(resyncs, 1)

  debug_log.on_dropped({ count = 12 }, tab)
  ok(find(buffer_text(st.buf), '12 suppressed (storm)'))
end)

test('debug: repeat_count marks merged duplicates', function()
  local st = debug_log.state(vim.api.nvim_get_current_tabpage())
  debug_log.on_snapshot({
    records = {
      { seq = 1, level = 'warn', target = 'mh', message = 'again', repeat_count = 3 },
      { seq = 2, level = 'warn', target = 'mh', message = 'once', repeat_count = 1 },
    },
  }, st.tab)
  local text = buffer_text(st.buf)
  ok(find(text, 'again (×3)'), text)
  ok(not find(text, '(×1)'), text)
end)

test('shell: input, resize and close carry the shell id', function()
  local sent = {}
  shell.setup({
    request = function(method, params)
      sent[#sent + 1] = { method, params }
    end,
  })
  local st = shell.open({ id = 'sh1' })
  shell.on_input(st, 'ls\r')
  eq(sent[#sent], { 'shell/input', { id = 'sh1', b64 = shell.base64_encode('ls\r') } })
  ok(not shell.on_output({ id = 'other', b64 = 'aGk=' }, st), 'foreign output accepted')
  ok(shell.on_output({ id = 'sh1', b64 = 'aGk=' }, st))
  shell.close(st)
  eq(sent[#sent], { 'shell/close', { id = 'sh1' } })
  pcall(vim.cmd, 'stopinsert')
end)

test('debug: trims at 20000 lines', function()
  local tab = vim.api.nvim_get_current_tabpage()
  local st = debug_log.state(tab)
  local lines = {}
  for i = 1, 20010 do
    lines[i] = 'line ' .. i
  end
  vim.bo[st.buf].modifiable = true
  vim.api.nvim_buf_set_lines(st.buf, 0, -1, false, lines)
  vim.bo[st.buf].modifiable = false
  st.records = {}
  for i = 1, 20010 do
    st.records[i] = { seq = i, level = 'info', target = 'mh', message = 'x' }
  end
  st.empty = false
  debug_log.trim(st)
  ok(vim.api.nvim_buf_line_count(st.buf) <= 20000)
  ok(#st.records <= 20000)
end)

test('cast: base64 and HUD formatting', function()
  eq(cast.base64_decode('aGVsbG8='), 'hello')
  local hud = cast.format_hud({ paused = false, position = 5, duration = 60, speed = 1, markers = {} })
  ok(find(hud, '00:05/01:00'))
  ok(find(hud, '1.0x'))
  ok(find(hud, '8%'))
end)

test('cast: open, frame and cleanup', function()
  local st = cast.open({ width = 40, height = 8 })
  ok(st and not st.closed)
  local buf = st.buf
  cast.on_frame({ data = 'aGk=' }, st)
  eq(st.frames, 1)
  cast.on_hud({ position = 10, duration = 60, paused = true }, st)
  eq(st.paused, true)
  ok(find(cast.format_hud(st), '⏸'))
  cast.close(st)
  ok(not vim.api.nvim_buf_is_valid(buf))
end)

test('cast: q notifies on_close with the cast id', function()
  local closed
  local st = cast.open({
    id = 'c42',
    width = 40,
    height = 8,
    on_close = function(id)
      closed = id
    end,
  })
  ok(st and not st.closed)
  vim.api.nvim_buf_call(st.buf, function()
    vim.cmd('normal q')
  end)
  eq(closed, 'c42')
  ok(st.closed)
end)

test('shell: base64 round trip', function()
  eq(shell.base64_encode('hello'), 'aGVsbG8=')
  eq(shell.base64_decode('aGVsbG8='), 'hello')
  eq(shell.base64_decode(shell.base64_encode('\0\1\255')), '\0\1\255')
end)

test('sidebar: responsive thresholds', function()
  eq(sidebar.mode(200), 'wide')
  eq(sidebar.mode(160), 'wide')
  eq(sidebar.mode(159), 'narrow')
  eq(sidebar.mode(100), 'narrow')
  eq(sidebar.mode(99), 'overlay')
  eq(#sidebar.PANELS, 9)
end)

test('sidebar: open, switch and close', function()
  local win = sidebar.open('workers')
  ok(win and vim.api.nvim_win_is_valid(win))
  eq(sidebar.current_panel(), 'workers')
  sidebar.switch(5)
  eq(sidebar.current_panel(), 'debug')
  sidebar.set_lines('debug', { 'one', 'two' })
  local buf = sidebar.buffer('debug')
  eq(vim.api.nvim_buf_get_lines(buf, 0, -1, false), { 'one', 'two' })
  sidebar.close()
  ok(not sidebar.visible())
end)

test('health: provider checks', function()
  local checks = health.checks()
  ok(#checks >= 6)
  local version_ok = false
  for _, check in ipairs(checks) do
    if find(check.name, 'Neovim >=') then
      version_ok = check.ok
    end
  end
  eq(version_ok, true)
end)

test('diff: AllowOnce restores origin tab/window and closes the diff tab', function()
  local origin_tab = vim.api.nvim_get_current_tabpage()
  local origin_win = vim.api.nvim_get_current_win()
  local tabs_before = #vim.api.nvim_list_tabpages()
  local sent
  diff.setup({
    decide = function(payload, cb)
      sent = payload
      cb(nil, { ok = true })
    end,
  })
  local id = 'approval-once'
  ok(diff.open({
    approval_id = id,
    tab = 't1',
    path = 'src/lib.rs',
    old = 'old line',
    new = 'new line',
    hash = 'hash-once',
  }))
  ok(diff.is_open(id))
  eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
  ok(vim.api.nvim_get_current_tabpage() ~= origin_tab)

  local bufs = diff.buffers(id)
  ok(bufs and #bufs == 2, 'missing diff buffers')
  local has_allow = false
  for _, mapping in ipairs(vim.api.nvim_buf_get_keymap(bufs[2], 'n')) do
    if mapping.lhs == 'a' then
      has_allow = true
    end
  end
  ok(has_allow, 'AllowOnce keymap missing')

  ok(diff.decide(id, 'AllowOnce'))
  eq(sent.decision, 'AllowOnce')
  eq(sent.approval_id, id)
  eq(sent.shown_hash, 'hash-once')
  eq(sent.tab, 't1')
  eq(vim.api.nvim_get_current_tabpage(), origin_tab)
  eq(vim.api.nvim_get_current_win(), origin_win)
  eq(#vim.api.nvim_list_tabpages(), tabs_before)
  ok(not diff.is_open(id))
end)

test('diff: AllowSession and AllowEdited bind the shown hash', function()
  local sent
  diff.setup({
    decide = function(payload, cb)
      sent = payload
      cb(nil, { ok = true })
    end,
  })

  local session_id = 'approval-session'
  diff.open({
    approval_id = session_id,
    tab = 't2',
    path = 'src/session.rs',
    old = 'a',
    new = 'b',
    hash = 'hash-session',
  })
  ok(diff.decide(session_id, 'AllowSession'))
  eq(sent.decision, 'AllowSession')
  eq(sent.shown_hash, 'hash-session')
  eq(sent.tab, 't2')

  local edited_id = 'approval-edited'
  diff.open({
    approval_id = edited_id,
    tab = 't2',
    path = 'src/edit.rs',
    old = 'before',
    new = 'after',
    hash = 'hash-edited',
  })
  local bufs = diff.buffers(edited_id)
  ok(bufs and #bufs == 2)
  vim.api.nvim_buf_set_lines(bufs[2], 0, -1, false, { 'edited', 'content' })
  ok(diff.decide(edited_id, 'AllowEdited'))
  eq(sent.decision, 'AllowEdited')
  eq(sent.content, 'edited\ncontent')
  eq(sent.shown_hash, 'hash-edited')
  eq(sent.tab, 't2')
end)

test('diff: opens from insert mode and Deny keeps the shown hash', function()
  local sent
  diff.setup({
    decide = function(payload, cb)
      sent = payload
      cb(nil, { ok = true })
    end,
  })
  local origin_tab = vim.api.nvim_get_current_tabpage()
  local origin_win = vim.api.nvim_get_current_win()
  local tabs_before = #vim.api.nvim_list_tabpages()
  local id = 'approval-deny'

  vim.cmd('startinsert')
  local opened, err = pcall(diff.open, {
    approval_id = id,
    tab = 't3',
    path = 'src/deny.rs',
    old = 'old',
    new = 'new',
    hash = 'hash-deny',
  })
  pcall(vim.cmd, 'stopinsert')
  ok(opened, err)
  ok(diff.is_open(id), 'diff refused to open from insert mode')
  ok(diff.decide(id, 'Deny'))
  eq(sent.decision, 'Deny')
  eq(sent.shown_hash, 'hash-deny')
  eq(sent.tab, 't3')
  eq(vim.api.nvim_get_current_tabpage(), origin_tab)
  eq(vim.api.nvim_get_current_win(), origin_win)
  eq(#vim.api.nvim_list_tabpages(), tabs_before)
end)

test('rpc: tab-tagged requests are framed correctly', function()
  local line = rpc.encode_tab('repl/submit', 't9', { text = 'hello' }, 42)
  local msg = vim.json.decode(line)
  eq(msg.jsonrpc, '2.0')
  eq(msg.id, 42)
  eq(msg.method, 'repl/submit')
  eq(msg.params.tab, 't9')
  eq(msg.params.text, 'hello')

  local tagged = rpc.with_tab('t2', { x = 1 })
  eq(tagged.tab, 't2')
  eq(tagged.x, 1)

  line = rpc.encode_tab('view/resync', 't3', nil, 7)
  msg = vim.json.decode(line)
  eq(msg.params.tab, 't3')
end)

test('rpc: dispatches tab-tagged notifications and buffered lines', function()
  local got = {}
  rpc.set_handlers({
    ['view/patch'] = function(params)
      got.patch = params
    end,
    ['status/update'] = function(params)
      got.status = params
    end,
    ['view/snapshot'] = function(params)
      got.snapshot = params
    end,
  })
  rpc.feed({
    '{"jsonrpc":"2.0","tab":"t3","method":"view/patch","params":{"rev":1}}',
    '{"jsonrpc":"2.0","method":"status/update","params":{"tab":"t4","busy":true}}',
    '',
  })
  eq(got.patch.tab, 't3')
  eq(got.patch.rev, 1)
  eq(got.status.tab, 't4')
  eq(got.status.busy, true)

  -- A line split across two stdout writes must be buffered until complete.
  rpc.feed({ '{"jsonrpc":"2.0","tab":"t5",' })
  rpc.feed({ '"method":"view/snapshot","params":{"rev":2}}', '' })
  eq(got.snapshot.tab, 't5')
  eq(got.snapshot.rev, 2)
  rpc.set_handlers({})
end)

test('store: dispatch tab_status coalesces dirty bits and flush_now updates activity + clears dirty', function()
  store.reset()
  local activities = {}
  store.setup({
    on_activity = function(tab, text)
      activities[#activities + 1] = { tab = tab, text = text }
    end,
    current_tab = function()
      return 1
    end,
  })

  store.dispatch({ type = 'tab_status', tab = 1, status = { model = 'sonnet', busy = true } })
  store.dispatch({ type = 'log_stats', error = 2, warn = 5, total = 20, ring_len = 10 })
  store.dispatch({ type = 'workers_count', count = 4 })

  local st = store.get()
  eq(st.dirty.winbar, true)
  eq(st.dirty.tabline, true)
  eq(st.dirty.statusline, true)
  eq(st.dirty.activity[1], true)
  eq(st.log_stats.error, 2)
  eq(st.log_stats.warn, 5)
  eq(st.workers_count, 4)
  eq(#activities, 0, 'dispatch must coalesce until flush')

  ok(store.flush_now())
  eq(#activities, 1)
  eq(activities[1].tab, 1)
  ok(find(activities[1].text, 'thinking'), activities[1].text)
  eq(st.dirty.winbar, false)
  eq(st.dirty.tabline, false)
  eq(st.dirty.statusline, false)
  eq(next(st.dirty.activity), nil)
  store.reset()
end)

test('store: tab_streaming on background tab sets unread and tab_focus clears it', function()
  store.reset()
  local active_tab = 1
  store.setup({
    on_activity = function() end,
    current_tab = function()
      return active_tab
    end,
  })

  store.dispatch({ type = 'tab_streaming', tab = 1 })
  eq(store.tab(1).streaming, true)
  ok(not store.tab(1).unread, 'active tab must not be marked unread')

  store.dispatch({ type = 'tab_streaming', tab = 2 })
  eq(store.tab(2).streaming, true)
  eq(store.tab(2).unread, true)

  active_tab = 2
  store.dispatch({ type = 'tab_focus', tab = 2 })
  eq(store.tab(2).unread, false)
  eq(store.get().dirty.tabline, true)
  eq(store.get().dirty.winbar, true)

  store.dispatch({ type = 'tab_close', tab = 2 })
  eq(store.tab(2), nil)
  store.reset()
end)

test('store: spinner_tick advances frame and stops automatically when all tabs become idle', function()
  store.reset()
  store.setup({
    on_activity = function() end,
    current_tab = function()
      return 1
    end,
  })

  store.dispatch({ type = 'tab_status', tab = 1, status = { busy = true } })
  ok(store.any_active())
  ok(store.is_spinning(), 'spinner timer should start when tab is active')
  local first_frame = store.spinner_frame()

  store.dispatch({ type = 'spinner_tick' })
  ok(store.spinner_frame() ~= first_frame, 'spinner_tick did not advance frame')
  eq(store.get().dirty.winbar, true)
  eq(store.get().dirty.tabline, true)
  eq(store.get().dirty.activity[1], true)

  store.dispatch({ type = 'tab_status', tab = 1, status = { busy = false } })
  eq(store.any_active(), false)
  eq(store.is_spinning(), false, 'spinner timer must stop when all tabs are idle')
  store.reset()
end)

local sidebar_opens = 0

test('init: loads isolated native layout without vim.ui.input', function()
  vim.env.MINI_HARNESS_NO_AUTOSTART = '1'
  vim.cmd('tabnew')
  local tab = vim.api.nvim_get_current_tabpage()

  local old_input, old_select = vim.ui.input, vim.ui.select
  local legacy_used = false
  vim.ui.input = function()
    legacy_used = true
    error('legacy vim.ui.input chat path must not be used')
  end
  vim.ui.select = function()
    legacy_used = true
    error('legacy vim.ui.select path must not be used')
  end
  -- Record side panel opens. (Widening `columns` instead would trip a Neovim
  -- draw_tabline assertion in headless -l mode.)
  local open = sidebar.open
  sidebar.open = function(...)
    sidebar_opens = sidebar_opens + 1
    return open(...)
  end
  local loaded, err = pcall(load, 'init')
  sidebar.open = open
  vim.ui.input, vim.ui.select = old_input, old_select
  ok(loaded, err)
  eq(legacy_used, false)

  eq(vim.v.servername, '')
  local mh = _G.mini_harness
  ok(mh, 'init did not expose _G.mini_harness')
  local cbuf = mh.chat.get(tab)
  local pbuf = mh.prompt.get(tab)
  ok(vim.fn.bufwinid(cbuf) ~= -1, 'native chat buffer is not in the layout')
  ok(vim.fn.bufwinid(pbuf) ~= -1, 'native prompt buffer is not in the layout')
  ok(#vim.api.nvim_tabpage_list_wins(tab) >= 2, 'chat + prompt split missing')

  eq(vim.o.exrc, false)
  eq(vim.o.modeline, false)
  eq(vim.o.modelineexpr, false)
  eq(vim.o.swapfile, false)
  eq(vim.o.undofile, false)
  eq(vim.o.shadafile, 'NONE')
  eq(vim.o.showtabline, 2)
  eq(vim.o.laststatus, 3)
  eq(vim.o.splitkeep, 'screen')
  eq(vim.o.termguicolors, true)
  eq(vim.o.mouse, 'a')
  eq(vim.g.mapleader, ' ')

  ok(find(vim.o.tabline, 'MhTabline'))
  ok(find(vim.go.winbar, 'MhWinbar'))
  ok(find(vim.o.statusline, 'MhStatusline'))
  ok(find(_G.MhTabline(), 'local'))
  mh.handlers['view/snapshot']({
    tab = mh.tab_id(tab),
    status = { model = 'sonnet', busy = true, workers = 3 },
  })
  ok(find(_G.MhTabline(), 'sonnet'), 'status/update did not reach the tabline')
  ok(find(_G.MhStatusline(), 'W:3'), 'worker count did not reach the statusline')
  ok(#vim.api.nvim_get_runtime_file('lua/mini_harness/health.lua', false) > 0,
    'runtime dir was not added to runtimepath')

  for _, lhs in ipairs({ '<Space>1', '<Space>2', '<Space>3', '<Space>4', '<Space>5', '<Space>6', '<Space>b', '<Space>d', '<Space>n', '<Space>m', '<Space>M', '<Space>B', '<Space>x', '<Space>r', '<Space>?', '<Space>t', '<Space>c', '<Space>h', 'gt', 'gT' }) do
    ok(vim.fn.maparg(lhs, 'n') ~= '', 'missing keymap ' .. lhs)
  end
end)

-- The tests below share the layout created by the init test above.
local function layout()
  local mh = _G.mini_harness
  local tab = vim.api.nvim_get_current_tabpage()
  local cbuf, pbuf = mh.chat.get(tab), mh.prompt.get(tab)
  return mh, tab, vim.fn.bufwinid(cbuf), vim.fn.bufwinid(pbuf)
end

local function assert_chat_window(win)
  eq(vim.wo[win].wrap, true)
  eq(vim.wo[win].linebreak, true)
  eq(vim.wo[win].breakindent, true)
  if vim.fn.has('nvim-0.10') == 1 then
    eq(vim.wo[win].smoothscroll, true)
  end
end

local function assert_only_chat_and_prompt()
  local mh, tab, cwin, pwin = layout()
  ok(not mh.sidebar.visible(tab), 'sidebar must start hidden')
  eq(#vim.api.nvim_tabpage_list_wins(tab), 2)
  eq(vim.api.nvim_win_get_width(cwin), vim.o.columns)
  eq(vim.api.nvim_win_get_width(pwin), vim.o.columns)
  ok(vim.api.nvim_win_get_position(cwin)[1] < vim.api.nvim_win_get_position(pwin)[1])
  ok(find(vim.wo[pwin].winbar, '❯ Prompt · <CR>/<M-CR> queue'), vim.wo[pwin].winbar)
  ok(find(vim.wo[cwin].winbar, 'MhWinbar'), vim.wo[cwin].winbar)
  assert_chat_window(cwin)
end

test('init: side panels hidden, prompt has its own winbar, also in new tabs', function()
  eq(sidebar_opens, 0, 'startup opened a side panel')
  assert_only_chat_and_prompt()
  local mh, tab, _, pwin = layout()
  mh.handlers['panel/update']({ tab = mh.tab_id(tab), panel = 'workers', lines = { 'w1' } })
  mh.handlers['status/update']({ tab = mh.tab_id(tab), busy = false })
  ok(not mh.sidebar.visible(tab), 'a panel update opened the sidebar')
  ok(find(vim.wo[pwin].winbar, 'Prompt'), 'status refresh replaced the prompt winbar')

  vim.api.nvim_set_current_win(pwin)
  local open, opens = mh.sidebar.open, 0
  mh.sidebar.open = function(...)
    opens = opens + 1
    return open(...)
  end
  mh.new_tab()
  mh.sidebar.open = open
  pcall(vim.cmd, 'stopinsert')
  eq(opens, 0, 'a new tab opened a side panel')
  assert_only_chat_and_prompt()
  vim.cmd('tabclose')
end)

test('chat: writing keys jump to the prompt, motions use screen lines', function()
  local _, _, cwin, pwin = layout()
  for _, lhs in ipairs({ 'i', 'a', 'I', 'A', 'o', 'O' }) do
    vim.api.nvim_set_current_win(cwin)
    press(lhs)
    eq(vim.api.nvim_get_current_win(), pwin, lhs .. ' did not focus the prompt')
    pcall(vim.cmd, 'stopinsert')
  end
  vim.api.nvim_set_current_win(cwin)
  for lhs, rhs in pairs({ j = 'gj', k = 'gk', ['<Down>'] = 'g<Down>', ['<Up>'] = 'g<Up>', ['0'] = 'g0', ['$'] = 'g$' }) do
    for _, mode in ipairs({ 'n', 'x' }) do
      eq(vim.fn.maparg(lhs, mode), rhs, mode .. ' ' .. lhs)
    end
  end

  -- A re-shown window gets the display options again.
  local cbuf = vim.api.nvim_win_get_buf(cwin)
  vim.api.nvim_win_set_buf(cwin, vim.api.nvim_create_buf(false, true))
  vim.wo[cwin].wrap = false
  vim.api.nvim_win_set_buf(cwin, cbuf)
  assert_chat_window(cwin)

  -- The prompt is reopened if it was closed.
  vim.api.nvim_win_close(pwin, true)
  vim.api.nvim_set_current_win(cwin)
  press('i')
  eq(vim.api.nvim_get_current_buf(), _G.mini_harness.prompt.get(vim.api.nvim_get_current_tabpage()))
  pcall(vim.cmd, 'stopinsert')
end)

test('init: help opens read-only without errors', function()
  local before = #vim.api.nvim_list_wins()
  for _, invoke in ipairs({
    function()
      press('<Space>?')
    end,
    function()
      vim.cmd('MhHelp')
    end,
  }) do
    vim.v.errmsg = ''
    invoke()
    eq(vim.v.errmsg, '')
    eq(#vim.api.nvim_list_wins(), before + 1, 'help window did not open')
    local buf = vim.api.nvim_get_current_buf()
    eq(vim.bo[buf].modifiable, false)
    local text = buffer_text(buf)
    for _, name in ipairs({ 'Model', 'Mode', 'Backend', 'Dashboard', 'NewTab', 'Workers', 'Servers', 'Approvals', 'Recordings', 'Debug', 'Settings', 'UiLog', 'Help', 'Close', 'Quit', 'Term', 'Palette', 'Sessions' }) do
      ok(find(text, ':Mh' .. name), 'help is missing :Mh' .. name)
    end
    ok(find(text, '<Space>m'), 'help is missing <Space>m')
    ok(find(text, '<Space>M'), 'help is missing <Space>M')
    ok(find(text, '<Space>B'), 'help is missing <Space>B')
    ok(find(text, '/exit'), 'help is missing /exit')
    ok(find(text, '/quit'), 'help is missing /quit')
    ok(find(text, ':qa'), 'help is missing :qa')
    press('q')
    eq(#vim.api.nvim_list_wins(), before)
  end
end)

test('init: MhDashboard / <Space>d open the dashboard, switch tabs and close cleanly', function()
  pcall(vim.cmd, 'stopinsert')
  local mh = _G.mini_harness
  local dashboard = mh.dashboard
  ok(dashboard, 'init did not expose the dashboard module')
  local cmds = vim.api.nvim_get_commands({})
  ok(cmds.MhDashboard ~= nil, 'missing :MhDashboard')
  ok(vim.fn.maparg('<Space>d', 'n') ~= '', 'missing <Space>d keymap')

  local ok_test, err = pcall(function()
    vim.cmd('MhDashboard')
    ok(dashboard.is_open(), ':MhDashboard did not open the dashboard')
    eq(dashboard.active_tab(), 1)

    press('2')
    eq(dashboard.active_tab(), 2, 'key 2 did not switch to Fleet & Pairing')
    press('3')
    eq(dashboard.active_tab(), 3, 'key 3 did not switch to Main & Schedules')
    dashboard.switch_tab('settings')
    eq(dashboard.active_tab(), 7, 'switch_tab("settings") failed')
    dashboard.switch_tab('workers')
    eq(dashboard.active_tab(), 2, 'switch_tab("workers") failed')

    press('q')
    ok(not dashboard.is_open(), 'q did not close the dashboard')

    press('<Space>d')
    ok(dashboard.is_open(), '<Space>d did not open the dashboard')
    vim.cmd('MhDashboard')
    ok(not dashboard.is_open(), ':MhDashboard did not toggle the dashboard closed')
  end)
  if dashboard.is_open() then
    dashboard.close()
  end
  ok(ok_test, err)
end)

test('init: MhModel, MhMode, MhBackend commands and keymaps submit slash pickers', function()
  local mh = _G.mini_harness
  local cmds = vim.api.nvim_get_commands({})
  for _, name in ipairs({ 'MhModel', 'MhMode', 'MhBackend' }) do
    ok(cmds[name] ~= nil, 'missing command :' .. name)
  end

  local submitted = {}
  local old_submit = mh.rpc.repl_submit
  mh.rpc.repl_submit = function(tid, text, _cb)
    submitted[#submitted + 1] = { tab = tid, text = text }
  end
  local ok_test, err = pcall(function()
    vim.cmd('MhModel')
    vim.cmd('MhMode')
    vim.cmd('MhBackend')
    press('<Space>m')
    press('<Space>M')
    press('<Space>B')
    eq(#submitted, 6)
    eq(submitted[1].text, '/model')
    eq(submitted[2].text, '/mode')
    eq(submitted[3].text, '/backend')
    eq(submitted[4].text, '/model')
    eq(submitted[5].text, '/mode')
    eq(submitted[6].text, '/backend')
  end)
  mh.rpc.repl_submit = old_submit
  ok(ok_test, err)
end)

test('init: model picker intent wires reasoning selector, <CR> value, and <C-b> backend switch', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local events = {}
  local old_pick = mh.rpc.ui_pick_result
  local old_submit = mh.rpc.repl_submit
  mh.rpc.ui_pick_result = function(t, payload)
    events[#events + 1] = { kind = 'pick_result', tab = t, payload = payload }
  end
  mh.rpc.repl_submit = function(t, text)
    events[#events + 1] = { kind = 'repl_submit', tab = t, text = text }
  end
  local ok_test, err = pcall(function()
    mh.handlers['ui/intent']({
      tab = tid,
      intent = 'open_picker',
      pick_id = 77,
      kind = 'model',
      command = 'model',
      title = 'model',
      backend = 'claude',
      current = 'opus',
      current_reasoning = 'low',
      reasoning_levels = { 'default', 'low', 'medium', 'high' },
      items = {
        { id = 'opus', value = 'opus', label = 'opus', description = 'Flagship' },
        { id = 'sonnet', value = 'sonnet', label = 'sonnet', description = 'Fast' },
      },
    })
    press('<Down>')
    press('<Right>')
    press('<CR>')
    eq(#events, 1)
    eq(events[1].kind, 'pick_result')
    eq(events[1].payload.picker_id, 77)
    eq(events[1].payload.value, 'sonnet medium')
    eq(events[1].payload.selected, 'sonnet medium')

    events = {}
    mh.handlers['ui/intent']({
      tab = tid,
      intent = 'open_picker',
      pick_id = 78,
      kind = 'model',
      command = 'model',
      title = 'model',
      backend = 'claude',
      reasoning_levels = { 'default', 'low', 'medium', 'high' },
      items = {
        { id = 'opus', value = 'opus', label = 'opus' },
      },
    })
    press('<C-b>')
    eq(#events, 2)
    eq(events[1].kind, 'pick_result')
    eq(events[1].payload.picker_id, 78)
    eq(events[1].payload.cancelled, true)
    eq(events[2].kind, 'repl_submit')
    eq(events[2].text, '/backend')
  end)
  mh.rpc.ui_pick_result = old_pick
  mh.rpc.repl_submit = old_submit
  vim.wait(20, function()
    return false
  end)
  ok(ok_test, err)
end)

test('init: model picker intent passes catalog backends to preview switch hint', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local old_pick = mh.rpc.ui_pick_result
  mh.rpc.ui_pick_result = function() end
  local function preview_text()
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      local cfg = vim.api.nvim_win_get_config(win)
      if cfg.relative ~= '' and not vim.w[win].mh_picker then
        local text = buffer_text(vim.api.nvim_win_get_buf(win))
        if find(text, 'Backend:') then
          return text
        end
      end
    end
    return ''
  end
  local ok_test, err = pcall(function()
    mh.handlers['catalog/update']({
      tab = tid,
      backends = {
        { id = 'alpha', value = 'alpha', description = 'Alpha' },
        { id = 'beta', value = 'beta', description = 'Beta' },
      },
    })
    mh.handlers['ui/intent']({
      tab = tid,
      intent = 'open_picker',
      pick_id = 79,
      kind = 'model',
      command = 'model',
      title = 'model',
      backend = 'claude',
      reasoning_levels = { 'low', 'high' },
      items = {
        { id = 'opus', value = 'opus', label = 'opus' },
      },
    })
    local text = preview_text()
    press('<Esc>')
    ok(find(text, 'Backend:     claude  (<C-b> to switch: alpha / beta)'), text)
  end)
  mh.rpc.ui_pick_result = old_pick
  vim.wait(20, function()
    return false
  end)
  ok(ok_test, err)
end)

local function check_panels()
  local mh, tab, _, pwin = layout()
  local names = {
    'Workers',
    'Servers',
    'Approvals',
    'Recordings',
    'Debug',
    'Settings',
    'Tokens',
    'Connections',
    'Audit',
  }
  for index, name in ipairs(names) do
    local panel = mh.sidebar.PANELS[index]
    vim.cmd('Mh' .. name)
    ok(mh.sidebar.visible(tab), name .. ' did not open')
    eq(mh.sidebar.current_panel(tab), panel)
    local bar = vim.api.nvim_eval_statusline(vim.wo.winbar, { use_winbar = true, maxwidth = 32 })
    eq(bar.str, '1W 2S 3A 4R 5L 6⚙ 7K 8C 9!')
    ok(bar.width <= 32)
    press('q')
    ok(not mh.sidebar.visible(tab))
    eq(vim.api.nvim_get_current_win(), pwin)

    press('<Space>' .. index)
    eq(mh.sidebar.current_panel(tab), panel)
    press('<Space>' .. index)
    ok(not mh.sidebar.visible(tab), name .. ' did not toggle off')
    eq(vim.api.nvim_get_current_win(), pwin)
  end

  vim.cmd('MhWorkers')
  vim.cmd('MhDebug')
  eq(mh.sidebar.current_panel(tab), 'debug')
  vim.cmd('MhClose')
  ok(not mh.sidebar.visible(tab))
  eq(vim.api.nvim_get_current_win(), pwin)
end

test('init: panel commands toggle, q returns to the prompt (overlay)', check_panels)

test('init: panel commands toggle, q returns to the prompt (32-column split)', function()
  local mode = sidebar.mode
  sidebar.mode = function()
    return 'narrow'
  end
  local passed, err = pcall(check_panels)
  sidebar.mode = mode
  ok(passed, err)
end)

test('init: MhDebug and <Space>5 show live mh_log buffer and trigger log/subscribe', function()
  local mh, tab, _, pwin = layout()
  local subscribed = {}
  local old_running = mh.rpc.is_running
  local old_subscribe = mh.rpc.log_subscribe
  mh.rpc.is_running = function()
    return true
  end
  mh.rpc.log_subscribe = function(tid, params, cb)
    subscribed[#subscribed + 1] = { tab = tid, params = params }
    if cb then
      cb(nil, { ok = true })
    end
  end

  vim.cmd('MhDebug')
  local ok_test, err = pcall(function()
    ok(mh.sidebar.visible(tab), 'debug panel did not open')
    eq(mh.sidebar.current_panel(tab), 'debug')
    local log_buf = mh.debug.get(tab)
    eq(vim.api.nvim_get_current_buf(), log_buf, ':MhDebug must display mh_log buffer')
    eq(vim.bo[log_buf].filetype, 'mh_log')
    eq(#subscribed, 1, 'opening debug panel must trigger log/subscribe when unsubscribed')

    local mapped = {}
    for _, m in ipairs(vim.api.nvim_buf_get_keymap(log_buf, 'n')) do
      mapped[m.lhs] = true
    end
    for _, lhs in ipairs({ '1', '2', '3', '4', '5', 'T', '/', 'F', 'C', 'E', 'q' }) do
      ok(mapped[lhs], 'mh_log missing keymap ' .. lhs)
    end

    mh.handlers['log/append']({
      tab = mh.tab_id(tab),
      records = {
        { seq = 101, level = 'warn', target = 'client::test', message = 'warn line' },
        { seq = 102, level = 'error', target = 'client::test', message = 'error line' },
      },
    })
    local text = buffer_text(log_buf)
    ok(find(text, 'warn line'), text)
    ok(find(text, 'error line'), text)
    local ns = vim.api.nvim_get_namespaces().mh_log
    ok(ns and #vim.api.nvim_buf_get_extmarks(log_buf, ns, 0, -1, {}) > 0, 'missing mh_log highlights')

    -- Pressing 5 filters to error only; 1 restores both.
    press('5')
    ok(not find(buffer_text(log_buf), 'warn line'))
    ok(find(buffer_text(log_buf), 'error line'))
    press('1')
    ok(find(buffer_text(log_buf), 'warn line'))
    mh.debug.clear(mh.debug.state(tab))

    press('q')
    ok(not mh.sidebar.visible(tab), 'q in debug panel did not close sidebar')
    eq(vim.api.nvim_get_current_win(), pwin)

    -- <Space>5 opens the same mh_log buffer and toggles off cleanly.
    press('<Space>5')
    eq(vim.api.nvim_get_current_buf(), log_buf)
    eq(#subscribed, 1, 'already subscribed must not re-subscribe')
    press('<Space>5')
    ok(not mh.sidebar.visible(tab))
    eq(vim.api.nvim_get_current_win(), pwin)
  end)

  mh.rpc.is_running = old_running
  mh.rpc.log_subscribe = old_subscribe
  if mh.sidebar.visible(tab) then
    mh.sidebar.close(tab)
  end
  ok(ok_test, err)
end)

test('init: UI log view is read-only and command errors are logged', function()
  local mh = _G.mini_harness
  ok(find(mh.logger.path(), state_home), 'tests must not use the real log')
  vim.cmd('MhUiLog')
  local buf = vim.api.nvim_get_current_buf()
  eq(vim.bo[buf].modifiable, false)
  local ui_lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  local first = vim.json.decode(ui_lines[1])
  eq(first.event, 'session_start')
  eq(first.mod, 'init')
  vim.cmd('MhClose')
  ok(not vim.api.nvim_buf_is_valid(buf))

  local open = mh.sidebar.open
  mh.sidebar.open = function()
    error('panel exploded')
  end
  local ran = pcall(vim.cmd, 'MhServers')
  mh.sidebar.open = open
  ok(ran, 'command error reached the UI')
  local file_lines = vim.fn.readfile(mh.logger.path())
  local last = vim.json.decode(file_lines[#file_lines])
  eq(last.level, 'ERROR')
  eq(last.mod, 'command :MhServers')
  ok(find(last.msg, 'panel exploded'), last.msg)
  ok(type(last.traceback) == 'string' and find(last.traceback, 'stack traceback'))
  ok(type(last.ctx) == 'table')
  vim.wait(20)
end)

test('chat: set_activity places and clears dimmed virt_lines without modifying text', function()
  local tab = vim.api.nvim_get_current_tabpage()
  chat.clear(tab)
  chat.begin_block('act1', { kind = 'assistant' }, tab)
  chat.append('act1', 'first line\nlast line', tab)
  local buf = chat.get(tab)
  local before = buffer_text(buf)

  chat.set_activity(tab, '⠋ thinking (1.2s)…')
  eq(buffer_text(buf), before, 'set_activity must not modify buffer text')
  local act_ns = vim.api.nvim_get_namespaces().mh_chat_activity
  ok(act_ns ~= nil, 'missing mh_chat_activity namespace')
  local marks = vim.api.nvim_buf_get_extmarks(buf, act_ns, 0, -1, { details = true })
  eq(#marks, 1)
  eq(marks[1][2], vim.api.nvim_buf_line_count(buf) - 1)
  eq(marks[1][4].virt_lines_above, false)
  eq(marks[1][4].virt_lines[1][1], { '⠋ thinking (1.2s)…', 'MhDim' })

  chat.set_activity(tab, '')
  eq(#vim.api.nvim_buf_get_extmarks(buf, act_ns, 0, -1, {}), 0)
  chat.set_activity(tab, '⠙ connecting (0.4s)…')
  eq(#vim.api.nvim_buf_get_extmarks(buf, act_ns, 0, -1, {}), 1)
  chat.set_activity(tab, nil)
  eq(#vim.api.nvim_buf_get_extmarks(buf, act_ns, 0, -1, {}), 0)
  chat.clear(tab)
end)

test('init: MhExit, MhQuit and ui/quit dispatch cleanly', function()
  local mh = _G.mini_harness
  local cmds = vim.api.nvim_get_commands({})
  ok(cmds.MhExit ~= nil, 'missing :MhExit')
  ok(cmds.MhQuit ~= nil, 'missing :MhQuit')

  local calls = {}
  local prev_on_quit = mh.on_quit
  mh.on_quit = function(params)
    calls[#calls + 1] = params or false
  end
  mh.rpc.set_handlers(mh.handlers)
  local ok_test, err = pcall(function()
    vim.cmd('MhExit')
    vim.cmd('MhQuit')
    mh.rpc.feed({ '{"jsonrpc":"2.0","method":"ui/quit","params":{"tab":"t1"}}', '' })
    eq(#calls, 3)
    eq(calls[3], { tab = 't1' })
  end)
  mh.rpc.set_handlers({})
  mh.on_quit = prev_on_quit
  ok(ok_test, err)
end)

test('init: MhWinbar, MhTabline and chat activity show live connecting/thinking spinner + elapsed', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local cbuf = mh.chat.get(tab)
  local act_ns = vim.api.nvim_get_namespaces().mh_chat_activity

  mh.handlers['status/update']({ tab = tid, connecting = true, busy = false })
  local wb = _G.MhWinbar()
  ok(find(wb, 'connecting'), wb)
  ok(wb:match('connecting %d+%.%ds') ~= nil, wb)
  local tl_initial = _G.MhTabline()
  ok(not find(tl_initial, '●') or tl_initial:match('[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]') ~= nil, tl_initial)
  ok(tl_initial:match('[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]') ~= nil, tl_initial)

  local spun = vim.wait(600, function()
    local cur = _G.MhWinbar()
    return cur:match('connecting %d+%.%ds') ~= nil and cur ~= wb
  end, 30)
  ok(spun, 'spinner did not advance automatically via timer')
  local marks = vim.api.nvim_buf_get_extmarks(cbuf, act_ns, 0, -1, { details = true })
  eq(#marks, 1)
  ok(find(marks[1][4].virt_lines[1][1][1], 'connecting'), marks[1][4].virt_lines[1][1][1])

  mh.handlers['status/update']({ tab = tid, connecting = false, busy = true })
  mh.store.flush_now()
  wb = _G.MhWinbar()
  ok(wb:match('[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] thinking %d+%.%ds') ~= nil, wb)
  marks = vim.api.nvim_buf_get_extmarks(cbuf, act_ns, 0, -1, { details = true })
  eq(#marks, 1)
  ok(find(marks[1][4].virt_lines[1][1][1], 'thinking'), marks[1][4].virt_lines[1][1][1])

  mh.handlers['status/update']({ tab = tid, connecting = false, busy = false })
  mh.store.flush_now()
  ok(find(_G.MhWinbar(), 'idle'), _G.MhWinbar())
  eq(#vim.api.nvim_buf_get_extmarks(cbuf, act_ns, 0, -1, {}), 0)

  -- Optimistic busy on non-slash prompt submit, cleared on RPC error.
  local pending_cb
  local old_submit = mh.rpc.repl_submit
  mh.rpc.repl_submit = function(_tid, _text, cb)
    pending_cb = cb
  end
  local ok_test, err = pcall(function()
    local pbuf = mh.prompt.get(tab)
    mh.prompt.set_text(pbuf, '/help')
    mh.prompt.submit(pbuf)
    mh.store.flush_now()
    ok(find(_G.MhWinbar(), 'idle'), 'slash submit must not mark busy')

    mh.prompt.set_text(pbuf, 'hello agent')
    mh.prompt.submit(pbuf)
    mh.store.flush_now()
    ok(_G.MhWinbar():match('thinking %d+%.%ds') ~= nil, 'optimistic busy missing: ' .. _G.MhWinbar())
    eq(#vim.api.nvim_buf_get_extmarks(cbuf, act_ns, 0, -1, {}), 1)
    pending_cb({ message = 'submit failed' })
    mh.store.flush_now()
    ok(find(_G.MhWinbar(), 'idle'), 'error callback did not clear busy')
    eq(#vim.api.nvim_buf_get_extmarks(cbuf, act_ns, 0, -1, {}), 0)
  end)
  mh.rpc.repl_submit = old_submit
  mh.handlers['status/update']({ tab = tid, connecting = false, busy = false })
  mh.store.flush_now()
  ok(ok_test, err)
end)

test('init: MhTabline shows unread marker on background streaming tab and TabEnter clears it', function()
  local mh, tab1 = layout()
  mh.new_tab()
  pcall(vim.cmd, 'stopinsert')
  local tab2 = vim.api.nvim_get_current_tabpage()
  ok(tab1 ~= tab2)

  -- Stream a delta on background tab1 while tab2 is focused.
  mh.handlers['view/patch']({
    tab = mh.tab_id(tab1),
    op = 'begin',
    id = 'bg1',
    block_kind = 'assistant',
    text = 'hi',
  })
  mh.store.flush_now()
  eq(mh.store.tab(tab1).unread, true)
  ok(find(_G.MhTabline(), '•'), 'background unread marker missing from MhTabline: ' .. _G.MhTabline())

  -- Switching back to tab1 triggers TabEnter -> tab_focus and clears unread.
  vim.api.nvim_set_current_tabpage(tab1)
  mh.store.flush_now()
  eq(mh.store.tab(tab1).unread, false)
  ok(not find(_G.MhTabline(), '•'), 'TabEnter did not clear unread marker: ' .. _G.MhTabline())

  vim.api.nvim_set_current_tabpage(tab2)
  vim.cmd('tabclose')
  mh.store.flush_now()
  eq(mh.store.tab(tab2), nil)
  mh.chat.clear(tab1)
end)

test('init: statusline hints /exit', function()
  ok(find(_G.MhStatusline(), '<Space>? help · /exit'), _G.MhStatusline())
end)

test('chat: multi-block streaming auto-scrolls inactive chat and never folds assistant blocks', function()
  local mh, tab, cwin, pwin = layout()
  local cbuf = mh.chat.get(tab)
  mh.chat.clear(tab)
  vim.api.nvim_set_current_win(pwin)

  -- Block 1: user
  mh.chat.begin_block('u1', { kind = 'user' }, tab)
  mh.chat.append('u1', 'user prompt line', tab)
  mh.chat.finish('u1', tab)

  -- Block 2: tool (folded)
  mh.chat.begin_block('t1', { kind = 'tool' }, tab)
  mh.chat.append('t1', 'tool out 1\ntool out 2\ntool out 3', tab)
  mh.chat.finish('t1', tab)
  local tool_start_line = mh.chat.fold_ranges(tab)[1].start + 1
  vim.api.nvim_win_call(cwin, function()
    vim.cmd('silent! normal! zM')
  end)
  local tool_folded = vim.api.nvim_win_call(cwin, function()
    return vim.fn.foldclosed(tool_start_line)
  end)
  eq(tool_folded, tool_start_line, 'tool block must be folded')

  -- Block 3: assistant with 40 lines of streamed deltas while focus stays in prompt
  mh.chat.begin_block('a1', { kind = 'assistant' }, tab)
  local assistant_start_line = vim.api.nvim_buf_line_count(cbuf)
  for i = 1, 40 do
    mh.chat.append('a1', (i > 1 and '\n' or '') .. 'assistant line ' .. i, tab)
  end

  eq(vim.api.nvim_get_current_win(), pwin, 'focus must remain in prompt')
  local last = vim.api.nvim_buf_line_count(cbuf)
  eq(vim.api.nvim_win_get_cursor(cwin)[1], last, 'mh_chat cursor must follow streaming deltas to last line')
  local win_info = vim.fn.getwininfo(cwin)[1]
  ok(win_info.topline > 1, 'inactive mh_chat viewport did not scroll down')
  ok(win_info.botline >= last, 'last line is off-screen (botline=' .. win_info.botline .. ', last=' .. last .. ')')

  local folds = vim.api.nvim_win_call(cwin, function()
    vim.cmd('silent! normal! zX')
    return { vim.fn.foldclosed(assistant_start_line), vim.fn.foldclosed(last) }
  end)
  eq(folds[1], -1, 'assistant first line must not be folded')
  eq(folds[2], -1, 'assistant last line must not be folded')
  mh.chat.clear(tab)
end)

test('picker: OpenCode-style grouped headers skipped by navigation, preserved by filter, and returns backend prefix', function()
  local items = {
    { header = true, label = 'Antigravity / Gemini (agy)', backend = 'agy' },
    { id = 'gemini-4-neon', value = 'gemini-4-neon', label = 'gemini-4-neon', description = 'Flagship', backend = 'agy', reasoning_levels = { 'low', 'medium', 'high', 'xhigh' } },
    { id = 'gemini-4-hydrogen', value = 'gemini-4-hydrogen', label = 'gemini-4-hydrogen', description = 'Fast', backend = 'agy', reasoning_levels = { 'low', 'medium', 'high' } },
    { header = true, label = 'Claude ACP (claude)', backend = 'claude' },
    { id = 'opus', value = 'opus', label = 'opus', description = 'Opus', backend = 'claude', reasoning_levels = { 'default', 'low', 'medium', 'high', 'max' } },
    { header = true, label = 'OpenCode ACP (opencode)', backend = 'opencode' },
    { id = 'deepseek/deepseek-flash', value = 'deepseek/deepseek-flash', label = 'deepseek/deepseek-flash', description = 'Fast DeepSeek', backend = 'opencode', reasoning_levels = { 'default', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max' } },
    { id = 'opencode/big-pickle', value = 'opencode/big-pickle', label = 'opencode/big-pickle', description = 'Pickle', backend = 'opencode', reasoning_levels = { 'default', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max' } },
  }

  local filtered = picker.filter(items, 'deepseek')
  eq(#filtered, 2, 'filter should keep matching opencode header + model')
  eq(filtered[1].header, true)
  eq(filtered[1].item.backend, 'opencode')
  eq(filtered[2].item.id, 'deepseek/deepseek-flash')

  local picked_value
  local p = picker.open({
    title = 'model',
    backend = 'agy',
    current = 'gemini-4-neon',
    current_reasoning = 'medium',
    reasoning_levels = { 'low', 'medium', 'high' },
    items = items,
    on_select = function(_item, value)
      picked_value = value
    end,
  })

  -- Initial cursor lands on gemini-4-neon (row 2, skipping header row 1) with * marker.
  eq(p.index, 2)
  local list_text = buffer_text(p.list_buf)
  ok(find(list_text, '▾ Antigravity / Gemini (agy)'), list_text)
  ok(find(list_text, '  ▸ gemini-4-neon *'), list_text)
  ok(find(list_text, '▾ Claude ACP (claude)'), list_text)
  ok(find(list_text, '▾ OpenCode ACP (opencode)'), list_text)

  -- k / <Up> at top selectable item must not move onto header row 1.
  press('k')
  eq(p.index, 2)
  press('<Up>')
  eq(p.index, 2)

  -- j / <Down> skips Claude and OpenCode headers.
  press('j')
  eq(p.full[p.index].item.id, 'gemini-4-hydrogen')
  press('j')
  eq(p.full[p.index].item.id, 'opus')
  press('<Down>')
  eq(p.full[p.index].item.id, 'deepseek/deepseek-flash')

  -- G and gg jump to last and first selectable items, skipping headers.
  press('G')
  eq(p.full[p.index].item.id, 'opencode/big-pickle')
  press('gg')
  eq(p.full[p.index].item.id, 'gemini-4-neon')

  -- Move back to opencode model, verify per-model reasoning levels and <CR> prefix.
  press('<Down>')
  press('<Down>')
  press('<Down>')
  eq(p.full[p.index].item.id, 'deepseek/deepseek-flash')
  ok(find(buffer_text(p.preview_buf), '[medium]'), buffer_text(p.preview_buf))
  press('<Right>')
  ok(find(buffer_text(p.preview_buf), '[high]'), buffer_text(p.preview_buf))
  press('<CR>')
  eq(picked_value, 'backend:opencode deepseek/deepseek-flash high')

  -- Selecting a model on the same backend omits the backend: prefix.
  local same_backend_val
  local p_same = picker.open({
    title = 'model',
    backend = 'agy',
    current = 'gemini-4-neon',
    current_reasoning = 'medium',
    items = items,
    on_select = function(_item, value)
      same_backend_val = value
    end,
  })
  press('<Down>')
  press('<CR>')
  eq(same_backend_val, 'gemini-4-hydrogen medium')
  ok(p_same.closed)
  vim.wait(20, function()
    return false
  end)
end)

test('prompt: <M-CR>/<C-s> send and <C-p>/<C-n> respect pumvisible() while keeping history working', function()
  local _, tab, _, pwin = layout()
  local buf = prompt.get(tab)
  vim.api.nvim_set_current_win(pwin)
  vim.api.nvim_win_set_buf(pwin, buf)

  local sent = {}
  local old_submit = prompt.submit
  prompt.setup({
    on_submit = function(_tab, text)
      sent[#sent + 1] = text
    end,
  })
  prompt.apply_history({ snapshot = { 'first hist', 'second hist' } }, tab)

  -- <M-CR> and <C-s> submit in Insert mode.
  prompt.set_text(buf, 'via meta cr')
  press('i<M-CR><Esc>')
  prompt.set_text(buf, 'via ctrl s')
  press('i<C-s><Esc>')
  eq(sent, { 'via meta cr', 'via ctrl s' })

  -- <C-p> / <C-n> step through history when popup menu is closed.
  prompt.set_text(buf, 'my draft')
  press('i<C-p><Esc>')
  eq(prompt.text(buf), 'second hist')
  press('i<C-p><Esc>')
  eq(prompt.text(buf), 'first hist')
  press('i<C-n><Esc>')
  eq(prompt.text(buf), 'second hist')
  press('i<C-n><Esc>')
  eq(prompt.text(buf), 'my draft')

  -- Verify <C-p> / <C-n> mappings are expr with pumvisible guard and do not hijack completion popup.
  prompt.apply_catalog({ commands = { 'model', 'mode' } })
  prompt.set_text(buf, '')
  press('i/mo<C-x><C-u><C-n><C-y><Esc>')
  eq(prompt.text(buf), '/model')
  prompt.clear(buf)
  local _ = old_submit
end)

test('chat: WinResized keeps bottom-pinned chat scrolled and a/o/O append cleanly', function()
  local mh, tab, cwin, pwin = layout()
  local cbuf = mh.chat.get(tab)
  local pbuf = mh.prompt.get(tab)
  mh.chat.clear(tab)
  prompt.clear(pbuf)

  mh.chat.begin_block('r1', { kind = 'assistant' }, tab)
  local lines = {}
  for i = 1, 50 do
    lines[i] = 'resize line ' .. i
  end
  mh.chat.append('r1', table.concat(lines, '\n'), tab)
  local last = vim.api.nvim_buf_line_count(cbuf)
  eq(vim.api.nvim_win_get_cursor(cwin)[1], last)

  -- Grow the prompt and check that WinResized keeps the bottom line visible.
  vim.api.nvim_set_current_win(pwin)
  local grown = {}
  for i = 1, 10 do
    grown[i] = 'prompt ' .. i
  end
  vim.api.nvim_buf_set_lines(pbuf, 0, -1, false, grown)
  prompt.resize(pbuf)
  vim.cmd('doautocmd WinResized')
  local win_info = vim.fn.getwininfo(cwin)[1]
  ok(win_info.botline >= last, 'WinResized left chat bottom off-screen: botline=' .. win_info.botline .. ', last=' .. last)

  -- a appends at true EOL, o opens a new line at end when non-empty.
  prompt.set_text(pbuf, 'hello')
  vim.api.nvim_set_current_win(cwin)
  press('a world<Esc>')
  eq(prompt.text(pbuf), 'hello world')
  vim.api.nvim_set_current_win(cwin)
  press('onext line<Esc>')
  eq(prompt.text(pbuf), 'hello world\nnext line')

  prompt.clear(pbuf)
  prompt.resize(pbuf)
  mh.chat.clear(tab)
end)

test('chat: regex markdown syntax highlights fenced languages under mh_chat', function()
  local mh, tab, cwin = layout()
  local cbuf = mh.chat.get(tab)
  eq(vim.bo[cbuf].filetype, 'mh_chat')
  eq(vim.bo[cbuf].syntax, 'markdown')
  for _, lang in ipairs({ 'json', 'python', 'rust', 'bash=sh', 'diff' }) do
    ok(vim.tbl_contains(vim.g.markdown_fenced_languages, lang), 'missing fenced language ' .. lang)
  end

  -- Earlier tests created this buffer before init.lua configured syntax.
  vim.api.nvim_buf_call(cbuf, function()
    vim.cmd('set syntax=OFF')
    vim.cmd('set syntax=markdown')
  end)
  mh.chat.clear(tab)
  mh.chat.begin_block('s1', { kind = 'assistant' }, tab)
  mh.chat.append('s1', table.concat({
    '```json', '{"key": true}', '```',
    '```python', 'def f():', '    return 1', '```',
    '```rust', 'fn main() {}', '```',
    '```bash', 'if true; then echo hi; fi', '```',
    '```diff', '+added', '```',
  }, '\n'), tab)
  mh.chat.finish('s1', tab)
  local function groups(lnum, col)
    return vim.api.nvim_win_call(cwin, function()
      return vim.tbl_map(function(id)
        return vim.fn.synIDattr(id, 'name')
      end, vim.fn.synstack(lnum, col))
    end)
  end
  for _, case in ipairs({
    { 2, 3, 'markdownHighlight_json', '^json' },
    { 5, 1, 'markdownHighlight_python', '^python' },
    { 9, 1, 'markdownHighlight_rust', '^rust' },
    { 12, 1, 'markdownHighlight_sh', '^sh' },
    { 15, 1, 'markdownHighlight_diff', '^diff' },
  }) do
    local stack = groups(case[1], case[2])
    eq(stack[1], case[3], vim.inspect(stack))
    ok(stack[2] and stack[2]:match(case[4]), 'no language group: ' .. vim.inspect(stack))
  end

  local pills = {}
  local ns = vim.api.nvim_get_namespaces().mh_chat_code
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(cbuf, ns, 0, -1, { details = true })) do
    pills[#pills + 1] = vim.trim(mark[4].virt_text[1][1])
  end
  eq(pills, { 'json', 'python', 'rust', 'bash', 'diff' })
  mh.chat.clear(tab)
end)

test('chat: <details> and fenced code fold, prose never does, <CR> toggles', function()
  local mh, tab, cwin = layout()
  mh.chat.clear(tab)
  vim.api.nvim_set_current_win(cwin)
  mh.chat.begin_block('f1', { kind = 'assistant' }, tab)
  -- Stream line by line so closing markers arrive after their openers.
  for i, line in ipairs({
    'intro prose', -- 1
    '<details>', -- 2
    '<summary>Detaylar</summary>',
    '```sh',
    'echo </details>',
    '```',
    '</details>', -- 7
    'middle prose', -- 8
    '```python', -- 9
    'print(1)',
    '```', -- 11
    'outro prose', -- 12
  }) do
    mh.chat.append('f1', (i > 1 and '\n' or '') .. line, tab)
  end
  mh.chat.finish('f1', tab)

  local spans = vim.tbl_map(function(r)
    return { r.start, r['end'], r.kind }
  end, mh.chat.fold_ranges(tab))
  eq(spans, { { 1, 6, 'details' }, { 8, 10, 'code' } })
  ok(find(mh.chat.foldtext(2), 'Detaylar'), mh.chat.foldtext(2))
  ok(find(mh.chat.foldtext(9), 'python'), mh.chat.foldtext(9))
  for _, lnum in ipairs({ 1, 8, 12 }) do
    eq(mh.chat.foldexpr(lnum), '0', 'prose line ' .. lnum)
    eq(vim.fn.foldlevel(lnum), 0, 'prose line ' .. lnum)
  end
  eq(vim.fn.foldclosed(2), 2, 'details must start collapsed')
  eq(vim.fn.foldclosedend(2), 7)
  eq(vim.fn.foldlevel(9), 1)
  eq(vim.fn.foldclosed(9), -1, 'code must start open')

  vim.api.nvim_win_set_cursor(cwin, { 9, 0 })
  press('<CR>')
  eq(vim.fn.foldclosed(9), 9)
  eq(vim.fn.foldclosedend(9), 11)
  -- Later output must not undo the user's choice.
  mh.chat.begin_block('f2', { kind = 'assistant' }, tab)
  mh.chat.append('f2', 'next', tab)
  eq(vim.fn.foldclosed(9), 9)
  -- Auto-follow may have moved the cursor to the new output.
  vim.api.nvim_win_set_cursor(cwin, { 9, 0 })
  press('<CR>')
  eq(vim.fn.foldclosed(9), -1)
  vim.api.nvim_win_set_cursor(cwin, { 2, 0 })
  press('<CR>')
  eq(vim.fn.foldclosed(2), -1)
  mh.chat.clear(tab)
end)

test('chat: 3+ consecutive tool calls collapse into a summary group, <CR> toggles, prose stays unfolded', function()
  local mh, tab, cwin = layout()
  local cbuf = mh.chat.get(tab)
  mh.chat.clear(tab)
  vim.api.nvim_set_current_win(cwin)

  mh.chat.begin_block('u1', { kind = 'user' }, tab)
  mh.chat.append('u1', 'inspect repo', tab)
  mh.chat.finish('u1', tab)

  local tools = {
    { id = 't1', title = 'read a.rs', text = 'line a1\nline a2' },
    { id = 't2', title = 'read b.rs', text = 'line b1\nline b2' },
    { id = 't3', title = 'read c.rs', text = 'line c1\nline c2' },
    { id = 't4', title = 'search foo', text = 'match 1\nmatch 2' },
    { id = 't5', title = 'search bar', text = 'match 3\nmatch 4' },
  }

  -- First 2 tool calls stay individual folds (< 3).
  for i = 1, 2 do
    mh.chat.begin_block(tools[i].id, { kind = 'tool', title = tools[i].title }, tab)
    mh.chat.append(tools[i].id, tools[i].text, tab)
    mh.chat.finish(tools[i].id, tab)
  end
  local two_ranges = mh.chat.fold_ranges(tab)
  eq(#two_ranges, 2)
  eq(two_ranges[1].kind, 'tool')
  eq(two_ranges[2].kind, 'tool')

  -- 3rd..5th consecutive tool calls merge into a single collapsed group;
  -- streaming updates the count cleanly without reopening.
  mh.chat.begin_block(tools[3].id, { kind = 'tool', title = tools[3].title }, tab)
  mh.chat.append(tools[3].id, tools[3].text, tab)
  local group_start = mh.chat.fold_ranges(tab)[1].start + 1
  eq(#mh.chat.fold_ranges(tab), 1)
  eq(mh.chat.fold_ranges(tab)[1].kind, 'tool_group')
  eq(vim.fn.foldclosed(group_start), group_start)
  ok(find(mh.chat.foldtext(group_start), '3 tool calls'), mh.chat.foldtext(group_start))
  mh.chat.finish(tools[3].id, tab)

  for i = 4, 5 do
    mh.chat.begin_block(tools[i].id, { kind = 'tool', title = tools[i].title }, tab)
    mh.chat.append(tools[i].id, tools[i].text, tab)
    mh.chat.finish(tools[i].id, tab)
  end

  mh.chat.begin_block('a1', { kind = 'assistant' }, tab)
  mh.chat.append('a1', 'prose line 1\nprose line 2', tab)
  mh.chat.finish('a1', tab)

  local ranges = mh.chat.fold_ranges(tab)
  eq(#ranges, 1)
  eq(ranges[1].kind, 'tool_group')
  eq(ranges[1].count, 5)
  local group_end = ranges[1]['end'] + 1
  eq(vim.fn.foldclosed(group_start), group_start, '5 tool calls must start collapsed')
  eq(vim.fn.foldclosedend(group_start), group_end)
  local summary = mh.chat.foldtext(group_start)
  eq(summary, '▸ 5 tool calls (read×3, search×2)')
  eq(vim.fn.foldtextresult(group_start), summary)

  -- User and assistant prose stay unfolded.
  local last = vim.api.nvim_buf_line_count(cbuf)
  for _, lnum in ipairs({ 1, last - 1, last }) do
    eq(mh.chat.foldexpr(lnum), '0', 'prose line ' .. lnum)
    eq(vim.fn.foldlevel(lnum), 0, 'prose line ' .. lnum)
    eq(vim.fn.foldclosed(lnum), -1, 'prose line ' .. lnum)
  end

  -- <CR> expands L1 tool_group while leaving each child tool collapsed as an L2 box.
  vim.api.nvim_win_set_cursor(cwin, { group_start, 0 })
  press('<CR>')
  local child1 = ranges[1].children[1]
  local child2 = ranges[1].children[2]
  eq(vim.fn.foldclosed(group_start), group_start, 'tool 1 must stay collapsed at level 2 after opening group')
  eq(vim.fn.foldclosedend(group_start), child1['end'] + 1, 'L1 group opened; L2 tool 1 ends at its own tail')
  eq(vim.fn.foldtextresult(group_start), '▸ tool · read a.rs (4 lines)')
  eq(vim.fn.foldclosed(child2.start + 1), child2.start + 1, 'tool 2 must stay collapsed at level 2')
  eq(vim.fn.foldtextresult(child2.start + 1), '▸ tool · read b.rs (4 lines)')

  -- Second <CR> on tool 1 opens ONLY tool 1; tool 2 stays collapsed.
  press('<CR>')
  eq(vim.fn.foldclosed(group_start), -1, 'second <CR> opens individual tool 1')
  eq(vim.fn.foldclosed(child2.start + 1), child2.start + 1, 'tool 2 remains closed while tool 1 is open')

  -- <CR> inside open tool 1 closes tool 1 back to its level-2 box.
  press('<CR>')
  eq(vim.fn.foldclosed(group_start), group_start)
  eq(vim.fn.foldclosedend(group_start), child1['end'] + 1)

  -- <S-CR> collapses the entire enclosing tool_group back to level 1.
  vim.api.nvim_win_set_cursor(cwin, { group_end, 0 })
  press('<S-CR>')
  eq(vim.fn.foldclosed(group_start), group_start, '<S-CR> inside group must collapse L1 group back')
  eq(vim.fn.foldclosedend(group_start), group_end)
  eq(vim.fn.foldtextresult(group_start), summary)
  mh.chat.clear(tab)
end)

local function job_running(job)
  return vim.fn.jobwait({ job }, 0)[1] == -1
end

test('init: MhTerm / <Space>t keep the terminal job alive across hide and close_and_kill ends it', function()
  local mh = _G.mini_harness
  local term = mh.float_term
  ok(term, 'init did not expose float_term')
  ok(vim.api.nvim_get_commands({}).MhTerm ~= nil, 'missing :MhTerm')
  pcall(vim.cmd, 'stopinsert')
  local origin = vim.api.nvim_get_current_tabpage()

  local ok_test, err = pcall(function()
    vim.cmd('MhTerm')
    ok(term.is_open(), ':MhTerm did not open the terminal')
    local buf = term.buf()
    eq(vim.bo[buf].buftype, 'terminal')
    local job = vim.b[buf].terminal_job_id
    ok(job_running(job), 'terminal job is not running')

    press('<Space>t')
    ok(not term.is_open(), '<Space>t did not hide the terminal')
    ok(vim.api.nvim_buf_is_valid(buf), 'hiding wiped the terminal buffer')
    ok(job_running(job), 'hiding killed the job')

    press('<Space>t')
    ok(term.is_open(), '<Space>t did not reopen the terminal')
    eq(term.buf(), buf)
    eq(vim.b[buf].terminal_job_id, job)

    -- Left open on another tab, one toggle brings it here.
    vim.cmd('tabnew')
    local other = vim.api.nvim_get_current_tabpage()
    vim.cmd('MhTerm')
    eq(vim.api.nvim_get_current_tabpage(), other)
    ok(term.is_open(), 'toggle from another tab only hid the terminal')
    eq(vim.api.nvim_get_current_buf(), buf)
    term.hide()
    vim.cmd('tabclose')

    term.close_and_kill()
    ok(not term.is_open())
    eq(term.buf(), nil)
    ok(not vim.api.nvim_buf_is_valid(buf), 'terminal buffer survived close_and_kill')
    ok(vim.wait(2000, function()
      return not job_running(job)
    end), 'job survived close_and_kill')
  end)
  term.close_and_kill()
  if vim.api.nvim_tabpage_is_valid(origin) then
    vim.api.nvim_set_current_tabpage(origin)
  end
  ok(ok_test, err)
end)

test('init: MhPalette / <Space>c filter, take arguments, execute and edit in prompt', function()
  local mh, tab = layout()
  local palette = mh.palette
  ok(palette, 'init did not expose palette')
  ok(vim.api.nvim_get_commands({}).MhPalette ~= nil, 'missing :MhPalette')
  pcall(vim.cmd, 'stopinsert')
  mh.handlers['catalog/update']({
    tab = mh.tab_id(tab),
    commands = {
      { name = '/model', aliases = {}, help = 'Switch model', busy_policy = 'reject', takes_arg = true },
      { name = '/status', aliases = {}, help = 'Show status', busy_policy = 'immediate', takes_arg = false },
      { name = '/catalogonly', aliases = {}, help = 'From the bridge', busy_policy = 'immediate', takes_arg = false },
    },
    models = { { value = 'opus-x' }, { value = 'sonnet-x' } },
  })

  local submitted = {}
  local old_submit = mh.rpc.repl_submit
  mh.rpc.repl_submit = function(_, text)
    submitted[#submitted + 1] = text
  end
  local function palette_text()
    local out = {}
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      if vim.w[win].mh_palette then
        out[#out + 1] = buffer_text(vim.api.nvim_win_get_buf(win))
      end
    end
    return table.concat(out, '\n')
  end

  local ok_test, err = pcall(function()
    vim.cmd('MhPalette')
    ok(palette.is_open(), ':MhPalette did not open the palette')
    ok(find(palette_text(), '/catalogonly'), 'bridge catalog was not passed to the palette')
    palette.set_query('/stat')
    ok(find(palette_text(), '/status'))
    ok(not find(palette_text(), '/catalogonly'), 'query did not filter')
    press('<CR>')
    ok(not palette.is_open())
    eq(submitted, { '/status' })

    press('<Space>c')
    ok(palette.is_open(), '<Space>c did not open the palette')
    palette.set_query('/model')
    press('<CR>')
    ok(palette.is_open(), 'a command with arguments must move to stage 2')
    ok(find(palette_text(), 'opus-x'), 'argument candidates missing')
    palette.set_query('/model son')
    ok(not find(palette_text(), 'opus-x'), 'arguments were not filtered')
    press('<Tab>')
    press('<CR>')
    ok(not palette.is_open())
    eq(submitted, { '/status', '/model sonnet-x' })

    press('<Space>c')
    palette.set_query('/model opus')
    press('<C-e>')
    ok(not palette.is_open())
    local pbuf = mh.prompt.get(tab)
    ok(vim.wait(500, function()
      return mh.prompt.text(pbuf) == '/model opus'
    end), '<C-e> did not fill the prompt')
    eq(vim.api.nvim_get_current_buf(), pbuf)
    eq(#submitted, 2, '<C-e> must not submit')
    mh.prompt.clear(pbuf)
  end)
  palette.close()
  mh.rpc.repl_submit = old_submit
  pcall(vim.cmd, 'stopinsert')
  ok(ok_test, err)
end)

test('init: MhSessions / <Space>h list, preview, resume here and in a new tab', function()
  local mh, tab = layout()
  ok(vim.api.nvim_get_commands({}).MhSessions ~= nil, 'missing :MhSessions')
  ok(type(mh.open_sessions) == 'function', 'init did not expose open_sessions')
  pcall(vim.cmd, 'stopinsert')
  local tid = mh.tab_id(tab)

  local calls = {}
  local old_request = mh.rpc.request
  mh.rpc.request = function(method, params, cb)
    calls[#calls + 1] = { method = method, params = params }
    if method == 'sessions/list' then
      cb(nil, { sessions = {
        { id = 's-free', label = '1h ago  first', detail = 'agy/default · 2 messages · s-free', locked = false },
        { id = 's-held', label = '2h ago  second', backend = 'claude', model = 'opus', message_count = 4, locked = true },
      } })
    elseif method == 'sessions/preview' then
      cb(nil, { id = params.id, lines = { 'session  ' .. params.id, 'cwd      /tmp/work', 'user: hello' } })
    elseif method == 'sessions/resume' then
      cb(nil, { tab = params.new_tab and 't-new' or params.tab })
    elseif cb then
      cb(nil, {})
    end
  end
  local function picker_text()
    local out = {}
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      if vim.api.nvim_win_get_config(win).relative ~= '' then
        out[#out + 1] = buffer_text(vim.api.nvim_win_get_buf(win))
      end
    end
    return table.concat(out, '\n')
  end
  local function called(method)
    return vim.tbl_filter(function(call)
      return call.method == method
    end, calls)
  end
  local function settle()
    vim.wait(50, function()
      return false
    end)
  end

  local ok_test, err = pcall(function()
    vim.cmd('MhSessions')
    eq(calls[1].method, 'sessions/list')
    eq(calls[1].params, { tab = tid, limit = 100 })
    local text = picker_text()
    ok(find(text, '1h ago  first'), text)
    ok(find(text, '🔒 2h ago  second'), text)
    ok(find(text, 'claude/opus · 4 messages'), text)
    eq(#called('sessions/preview'), 0, 'preview must be debounced')
    ok(vim.wait(1000, function()
      return find(picker_text(), 'cwd      /tmp/work')
    end), 'preview did not reach the preview pane')
    eq(called('sessions/preview')[1].params, { id = 's-free' })
    settle()
    eq(#called('sessions/preview'), 1, 'a cached preview was requested again')

    press('<CR>')
    eq(called('sessions/resume')[1].params, { tab = tid, id = 's-free', new_tab = false })
    settle()
    eq(vim.api.nvim_get_current_tabpage(), tab)

    press('<Space>h')
    eq(#called('sessions/list'), 2, '<Space>h did not list sessions')
    press('<Down>')
    press('<C-t>')
    ok(vim.wait(1000, function()
      return vim.api.nvim_get_current_tabpage() ~= tab
    end), '<C-t> did not open a new tab')
    local resume = called('sessions/resume')[2].params
    eq(resume.id, 's-held')
    eq(resume.new_tab, true)
    local new_page = vim.api.nvim_get_current_tabpage()
    eq(mh.tab_id(new_page), 't-new')
    eq(mh.resolve_tab('t-new'), new_page)
    ok(vim.fn.bufwinid(mh.prompt.get(new_page)) ~= -1, 'new tab has no layout')
    vim.cmd('tabclose')
  end)
  mh.rpc.request = old_request
  pcall(vim.cmd, 'stopinsert')
  if vim.api.nvim_tabpage_is_valid(tab) then
    vim.api.nvim_set_current_tabpage(tab)
  end
  ok(ok_test, err)
end)

test('init: assistant begin op with model renders Assistant · <model> header', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  mh.chat.clear(tab)
  mh.handlers['view/patch']({
    tab = tid,
    rev = 1,
    ops = {
      { op = 'begin', id = 701, block_kind = 'assistant', model = 'claude-sonnet-4', time = '14:22', text = 'hi' },
      { op = 'finish', id = 701, status = 'complete' },
    },
  })
  local cbuf = mh.chat.get(tab)
  local ns = vim.api.nvim_get_namespaces().mh_chat
  local blk = mh.chat.state(tab).blocks[701]
  ok(blk ~= nil, 'assistant block not created')
  local mark = vim.api.nvim_buf_get_extmark_by_id(cbuf, ns, blk.header_mark, { details = true })
  eq(mark[3].virt_lines[1][1], { '━━ Assistant · claude-sonnet-4 · 14:22 ━━', 'MhAssistant' })
  mh.chat.clear(tab)
end)

test('init: WinClosed closes prompt when chat closes, and keeps chat open when prompt closes', function()
  local mh = _G.mini_harness
  local origin_tab = vim.api.nvim_get_current_tabpage()
  pcall(vim.cmd, 'stopinsert')

  -- Case 1: Closing mh_chat in a tab closes mh_prompt too without E444/E855.
  vim.cmd('tabnew')
  local t2 = vim.api.nvim_get_current_tabpage()
  local st2 = mh.layout(t2)
  local cwin2, pwin2 = st2.chat, st2.prompt
  ok(vim.api.nvim_win_is_valid(cwin2) and vim.api.nvim_win_is_valid(pwin2))
  vim.v.errmsg = ''
  vim.api.nvim_set_current_win(cwin2)
  vim.cmd('close')
  ok(vim.wait(500, function()
    return not vim.api.nvim_win_is_valid(pwin2)
  end), 'closing mh_chat did not close mh_prompt')
  eq(mh.layouts[t2], nil)
  eq(vim.v.errmsg, '', 'WinClosed raised an error: ' .. vim.v.errmsg)
  eq(vim.api.nvim_get_current_tabpage(), origin_tab)

  -- Case 2: Closing mh_prompt keeps mh_chat open and pressing i reopens mh_prompt.
  vim.cmd('tabnew')
  local t3 = vim.api.nvim_get_current_tabpage()
  local st3 = mh.layout(t3)
  local cwin3, pwin3 = st3.chat, st3.prompt
  vim.api.nvim_set_current_win(pwin3)
  vim.cmd('close')
  ok(vim.api.nvim_win_is_valid(cwin3), 'closing mh_prompt must leave mh_chat open')
  ok(not vim.api.nvim_win_is_valid(pwin3))
  eq(mh.layouts[t3].prompt, nil)
  vim.api.nvim_set_current_win(cwin3)
  press('ihello<Esc>')
  local reopened = mh.layouts[t3] and mh.layouts[t3].prompt
  ok(reopened and vim.api.nvim_win_is_valid(reopened), 'i in mh_chat did not reopen mh_prompt')
  eq(mh.prompt.text(mh.prompt.get(t3)), 'hello')
  mh.prompt.clear(mh.prompt.get(t3))

  vim.api.nvim_set_current_win(cwin3)
  vim.cmd('close')
  ok(vim.wait(500, function()
    return not vim.api.nvim_tabpage_is_valid(t3)
  end))
  if vim.api.nvim_tabpage_is_valid(origin_tab) then
    vim.api.nvim_set_current_tabpage(origin_tab)
  end
end)

test('init: Volt Dashboard settings checkboxes persist via /settings and reflect status/update', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local submitted = {}
  local old_submit = mh.rpc.repl_submit
  mh.rpc.repl_submit = function(_, text)
    submitted[#submitted + 1] = text
  end

  local ok_test, err = pcall(function()
    mh.handlers['status/update']({
      tab = tid,
      status = {
        backend = 'agy',
        model = 'gemini-4-neon',
        mode = 'auto-read',
        show_thoughts = false,
        rtk = false,
        compact_native = false,
      },
    })
    mh.open_dashboard(7)
    ok(mh.dashboard.is_open(), 'dashboard did not open on Settings tab')
    eq(mh.dashboard.active_tab(), 7, 'dashboard did not open on Settings tab (7)')
    -- Tab 7 clickables start at the 3 checkboxes: Show Thoughts, RTK, Native Compact.
    press('<CR>')
    press('j')
    press('<CR>')
    press('j')
    press('<CR>')
    eq(submitted, {
      '/settings thoughts on',
      '/settings rtk on',
      '/settings compact native on',
    })
    mh.dashboard.close()
  end)
  mh.dashboard.close()
  mh.rpc.repl_submit = old_submit
  ok(ok_test, err)
end)

test('init: Admin panels, worker controls with confirmation, and ephemeral token secret float', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local calls = {}
  local old_request = mh.rpc.request
  local old_confirm = mh.confirm
  mh.rpc.request = function(method, params, cb)
    calls[#calls + 1] = { method = method, params = params }
    if cb then
      cb(nil, { ok = true })
    end
  end

  local ok_test, err = pcall(function()
    -- Workers panel: approve without prompt, restart with confirmation (cancel then accept).
    mh.handlers['panel/update']({
      tab = tid,
      panel = 'workers',
      lines = {
        '# workers',
        'w-1  online [pending]  host1  linux/x86_64  tasks=0  [prod]',
      },
    })
    vim.cmd('MhWorkers')
    vim.api.nvim_win_set_cursor(0, { 2, 0 })
    press('a')
    eq(calls[#calls].method, 'admin/worker_control')
    eq(calls[#calls].params.worker_id, 'w-1')
    eq(calls[#calls].params.action, 'approve')

    local before = #calls
    mh.confirm = function()
      return false
    end
    press('R')
    eq(#calls, before, 'cancelled restart must not send RPC')

    mh.confirm = function()
      return true
    end
    press('R')
    eq(calls[#calls].method, 'admin/worker_control')
    eq(calls[#calls].params.action, 'restart')
    press('q')

    -- Approvals panel: [server] approval decided with y.
    mh.handlers['panel/update']({
      tab = tid,
      panel = 'approvals',
      lines = {
        '# approvals',
        '[server] apr_77  worker=w-1  [exec]  run deploy',
      },
    })
    vim.cmd('MhApprovals')
    vim.api.nvim_win_set_cursor(0, { 2, 0 })
    press('y')
    eq(calls[#calls].method, 'admin/approval_decide')
    eq(calls[#calls].params.approval_id, 'apr_77')
    eq(calls[#calls].params.allow, true)
    press('q')

    -- Recordings panel: [server] recording opens via admin/recording_open.
    mh.handlers['panel/update']({
      tab = tid,
      panel = 'recordings',
      lines = {
        '# recordings',
        '[server] rec-99  worker=w-1  1.5s  100B',
      },
    })
    vim.cmd('MhRecordings')
    vim.api.nvim_win_set_cursor(0, { 2, 0 })
    press('<CR>')
    eq(calls[#calls].method, 'admin/recording_open')
    eq(calls[#calls].params.id, 'rec-99')
    press('q')

    -- Connections panel: disconnect with confirmation.
    mh.handlers['panel/update']({
      tab = tid,
      panel = 'connections',
      lines = {
        '# connections',
        '42  worker  w-1  127.0.0.1:9000  online  token=ci  5s',
      },
    })
    vim.cmd('MhConnections')
    vim.api.nvim_win_set_cursor(0, { 2, 0 })
    press('d')
    eq(calls[#calls].method, 'admin/connection_disconnect')
    eq(calls[#calls].params.conn_id, 42)
    press('q')

    -- Ephemeral token secret float: nofile, wipe, noswapfile, never logged.
    local secret_val = 'mh_ctl_EPHEMERAL_SECRET_4242'
    mh.handlers['admin/token_created']({
      tab = tid,
      id = 'tk_9',
      name = 'ops',
      role = 'ctl',
      secret = secret_val,
    })
    local sec_buf = vim.api.nvim_get_current_buf()
    eq(vim.bo[sec_buf].buftype, 'nofile')
    eq(vim.bo[sec_buf].bufhidden, 'wipe')
    eq(vim.bo[sec_buf].swapfile, false)
    ok(find(buffer_text(sec_buf), secret_val), 'secret not displayed in ephemeral float')
    press('q')
    ok(not vim.api.nvim_buf_is_valid(sec_buf), 'ephemeral secret buffer must wipe on close')
    local log_path = mh.logger.path()
    if log_path and vim.fn.filereadable(log_path) == 1 then
      local log_text = table.concat(vim.fn.readfile(log_path), '\n')
      ok(not find(log_text, secret_val), 'token secret leaked into UI log!')
    end
  end)

  mh.rpc.request = old_request
  mh.confirm = old_confirm
  mh.sidebar.close(tab)
  ok(ok_test, err)
end)

test('dashboard: all 7 tabs switch and render without errors', function()
  local mh = _G.mini_harness
  local dashboard = mh.dashboard
  if dashboard.is_open() then
    dashboard.close()
  end
  -- Tabs 2-6 request admin data on entry; keep those RPCs off the real bridge.
  local old_request = mh.rpc.request
  local old_notify = vim.notify
  local notices = {}
  mh.rpc.request = function() end
  vim.notify = function(msg, level)
    if level == vim.log.levels.WARN or level == vim.log.levels.ERROR then
      notices[#notices + 1] = tostring(msg)
    end
  end

  local ok_test, err = pcall(function()
    mh.open_dashboard(1)
    ok(dashboard.is_open(), 'dashboard did not open on Overview')
    for i = 1, 7 do
      dashboard.switch_tab(i)
      eq(dashboard.active_tab(), i, ('tab %d did not become active'):format(i))
      local text = buffer_text(vim.api.nvim_get_current_buf())
      ok(#text > 0, ('tab %d rendered an empty buffer'):format(i))
    end
    eq(notices, {}, 'dashboard reported errors while rendering tabs')
  end)

  vim.notify = old_notify
  mh.rpc.request = old_request
  if dashboard.is_open() then
    dashboard.close()
  end
  ok(ok_test, err)
end)

test('dashboard: Accounts tab shows 5h/7d quota bars, DeepSeek detail and #priority', function()
  local mh = _G.mini_harness
  local dashboard = mh.dashboard
  if dashboard.is_open() then
    dashboard.close()
  end
  local old_request = mh.rpc.request
  local calls = {}
  mh.rpc.request = function(method, params)
    calls[#calls + 1] = { method = method, params = params }
  end

  local ok_test, err = pcall(function()
    mh.open_dashboard(5)
    ok(dashboard.is_open(), 'dashboard did not open on Accounts & Quotas')
    eq(dashboard.active_tab(), 5)
    -- Entering the tab must route the admin RPC through on_admin -> rpc.request.
    local requested = false
    for _, c in ipairs(calls) do
      if c.method == 'admin/accounts_usage' then
        requested = true
      end
    end
    ok(requested, 'Accounts tab did not request admin/accounts_usage')

    dashboard.set_panel('accounts', {
      accounts = {
        {
          name = 'claude-main',
          backend = 'claude',
          priority = 1,
          enabled = true,
          quotas = {
            { label = '5h', remaining_pct = 42, resets_in = '2h' },
            { label = '7d', remaining_pct = 12, resets_in = '3d' },
          },
        },
        {
          name = 'deepseek-1',
          backend = 'opencode',
          priority = 2,
          enabled = true,
          quotas = {
            { label = 'bal', remaining_pct = 80, detail = 'DeepSeek balance 12.30 CNY' },
          },
        },
      },
      quota_summary = 'five-hour 42% · seven-day 12%',
      quota_level = 'crit',
    })

    local buf = vim.api.nvim_get_current_buf()
    local parts = { buffer_text(buf) }
    for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })) do
      local d = mark[4]
      if d and type(d.virt_text) == 'table' then
        for _, chunk in ipairs(d.virt_text) do
          if type(chunk[1]) == 'string' then
            parts[#parts + 1] = chunk[1]
          end
        end
      end
    end
    local text = table.concat(parts, '\n')
    ok(find(text, 'Accounts & Quotas (2)'), 'accounts header with count is missing')
    ok(find(text, '5h'), '5h quota label is missing')
    ok(find(text, '7d'), '7d quota label is missing')
    ok(find(text, ' 42%'), '5h remaining percentage is missing')
    ok(find(text, ' 12%'), '7d remaining percentage is missing')
    ok(find(text, '━'), 'quota progress bar fill is missing')
    ok(find(text, 'DeepSeek balance 12.30 CNY'), 'DeepSeek detail line is missing')
    ok(find(text, '#1'), 'priority #1 is missing')
    ok(find(text, '#2'), 'priority #2 is missing')
    ok(find(text, 'five-hour 42%'), 'quota summary line is missing')
  end)

  mh.rpc.request = old_request
  if dashboard.is_open() then
    dashboard.close()
  end
  ok(ok_test, err)
end)

test('statusline: quota_summary and quota_level pick the matching MhQuota highlight', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  local cases = {
    { level = 'ok', group = 'MhQuotaOk' },
    { level = 'warn', group = 'MhQuotaWarn' },
    { level = 'crit', group = 'MhQuotaCrit' },
  }

  local ok_test, err = pcall(function()
    for _, case in ipairs(cases) do
      mh.handlers['view/snapshot']({
        tab = tid,
        quota_summary = 'q 5h:42 7d:12',
        quota_level = case.level,
      })
      local line = _G.MhStatusline()
      ok(find(line, '%#' .. case.group .. '#q 5h:42 7d:12%*'),
        case.level .. ' quota segment is missing from the statusline: ' .. line)
      for _, other in ipairs(cases) do
        if other.group ~= case.group then
          ok(not find(line, '%#' .. other.group .. '#'),
            case.level .. ' statusline must not use ' .. other.group)
        end
      end
    end
  end)

  -- Clear the quota segment so later statusline assertions are unaffected.
  mh.handlers['view/snapshot']({ tab = tid, quota_summary = '' })
  ok(ok_test, err)
end)

test('redaction: rpc.redact and debug log mask pair_code and secret values', function()
  local params = {
    pair_code = 'PAIR-ABC-123',
    worker = 'w-1',
    nested = { api_key = 'sk-live-SECRET', token = 'tok_SECRET', name = 'keep-me' },
  }
  local masked = rpc.redact(params)
  eq(masked.pair_code, '[REDACTED]', 'rpc.redact did not mask pair_code')
  eq(masked.worker, 'w-1')
  eq(masked.nested.api_key, '[REDACTED]', 'rpc.redact did not mask api_key')
  eq(masked.nested.token, '[REDACTED]', 'rpc.redact did not mask token')
  eq(masked.nested.name, 'keep-me')
  eq(params.pair_code, 'PAIR-ABC-123', 'rpc.redact must not mutate its input')

  -- camelCase keys are matched case-insensitively.
  local camel = rpc.redact({ accessToken = 'CAMEL-TOK-1', pairCode = 'CAMEL-PAIR-2', authorization = 'Bearer x', sessionCookie = 'c', apiKey = 'k', label = 'keep' })
  eq(camel.accessToken, '[REDACTED]', 'rpc.redact did not mask accessToken')
  eq(camel.pairCode, '[REDACTED]', 'rpc.redact did not mask pairCode')
  eq(camel.authorization, '[REDACTED]', 'rpc.redact did not mask authorization')
  eq(camel.sessionCookie, '[REDACTED]', 'rpc.redact did not mask cookie')
  eq(camel.apiKey, '[REDACTED]', 'rpc.redact did not mask apiKey')
  eq(camel.label, 'keep', 'rpc.redact masked a non-secret key')

  -- Past depth 16 the subtree is withheld instead of copied through.
  local deep = { leaf = 'DEEP-LEAF-VALUE' }
  for _ = 1, 20 do
    deep = { child = deep }
  end
  local deep_json = vim.json.encode(rpc.redact(deep))
  ok(find(deep_json, '[REDACTED]'), 'deep table was not withheld: ' .. deep_json)
  ok(not find(deep_json, 'DEEP-LEAF-VALUE'), 'deep table leaked past depth 16')

  local tab = vim.api.nvim_get_current_tabpage()
  local st = debug_log.state(tab)
  debug_log.clear(st)
  debug_log.on_snapshot({
    seq = 1,
    records = {
      {
        seq = 1,
        level = 'info',
        target = 'mh::pair',
        ts_ms = 0,
        message = 'pairing pair_code=PAIR-ABC-123',
        fields = { pair_code = 'PAIR-ABC-123', worker = 'w-1' },
      },
      {
        seq = 2,
        level = 'info',
        target = 'mh::auth',
        ts_ms = 0,
        message = 'camel pairCode=CAMEL-PAIR-9 {"accessToken":"JSONSECRET9"} mht_secret123 Bearer xyz',
        fields = { accessToken = 'FIELDSECRET7', worker = 'w-2' },
      },
    },
  }, tab)
  local text = buffer_text(st.buf)
  ok(find(text, '[REDACTED]'), 'debug log did not mask pair_code')
  ok(not find(text, 'PAIR-ABC-123'), 'pair_code leaked into the debug log')
  ok(find(text, 'worker=w-1'), 'non-secret field was dropped from the debug log')

  -- camelCase, JSON, mht_ and Bearer forms in free text and fields.
  ok(not find(text, 'CAMEL-PAIR-9'), 'camelCase pairCode leaked into the debug log')
  ok(find(text, 'pairCode=[REDACTED]'), 'pairCode= was not masked: ' .. text)
  ok(not find(text, 'JSONSECRET9'), 'JSON accessToken leaked into the debug log')
  ok(find(text, '"accessToken":"[REDACTED]"'), 'JSON accessToken was not masked: ' .. text)
  ok(not find(text, 'mht_secret123'), 'mht_ token leaked into the debug log')
  ok(find(text, 'mht_[REDACTED]'), 'mht_ token was not masked: ' .. text)
  ok(not find(text, 'Bearer xyz'), 'Bearer credential leaked into the debug log')
  ok(find(text, 'Bearer [REDACTED]'), 'Bearer credential was not masked: ' .. text)
  ok(not find(text, 'FIELDSECRET7'), 'camelCase field value leaked into the debug log')
  ok(find(text, 'worker=w-2'), 'non-secret field was dropped from the second record')
end)

-- safe.*, picker accounts, settings editor and dashboard menu ----------------
do
  local safe = package.loaded['mh.safe']

  local function tick()
    vim.wait(30, function()
      return false
    end)
  end

  -- Buffer text plus virtual text (Volt draws everything as extmarks).
  local function screen_text(buf)
    local parts = { buffer_text(buf) }
    for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })) do
      local line = {}
      for _, chunk in ipairs(mark[4] and mark[4].virt_text or {}) do
        line[#line + 1] = chunk[1]
      end
      parts[#parts + 1] = table.concat(line)
    end
    return table.concat(parts, '\n')
  end

  test('safe: stale handles and nil input are ignored', function()
    for _, handle in ipairs({ 999999, 'x', false }) do
      eq(safe.buf_ok(handle), false)
      eq(safe.set_lines(handle, 0, -1, { 'a' }), false)
      eq(safe.set_bo(handle, 'modifiable', true), false)
      eq(safe.set_wo(handle, 'wrap', true), false)
      eq(safe.close_win(handle, true), false)
      eq(safe.del_buf(handle), false)
      eq(safe.set_cursor(handle, { 1, 0 }), false)
    end
    eq(safe.close_win(nil), false)
    eq(safe.del_buf(nil), false)
    eq(safe.tbl(nil), {})
    eq(safe.str(nil, 'd'), 'd')
    eq(safe.num('x', 3), 3)
  end)

  test('safe: set_lines splits embedded newlines and stringifies values', function()
    local buf = vim.api.nvim_create_buf(false, true)
    safe.set_bo(buf, 'modifiable', false)
    eq(safe.set_lines(buf, 0, -1, { 'a\nb', 7 }), true)
    eq(vim.api.nvim_buf_get_lines(buf, 0, -1, false), { 'a', 'b', '7' })
    eq(vim.bo[buf].modifiable, false)
    eq(safe.set_lines(buf, 0, -1, nil), true)
    safe.del_buf(buf)
  end)

  test('safe: feedkeys only ever feeds a translated string (prompt tab_complete regression)', function()
    local old = vim.api.nvim_feedkeys
    local fed = {}
    vim.api.nvim_feedkeys = function(keys)
      fed[#fed + 1] = keys
    end
    local ok_test, err = pcall(function()
      eq(safe.feedkeys('<Tab>', 'n'), true)
      eq(fed[1], '\t')
      eq(safe.feedkeys(nil), false)
      eq(#fed, 1)
      local buf = vim.api.nvim_create_buf(false, true)
      prompt.tab_complete(buf)
      eq(type(fed[#fed]), 'string')
      safe.del_buf(buf)
    end)
    vim.api.nvim_feedkeys = old
    ok(ok_test, err)
  end)

  test('safe: load caches modules', function()
    ok(safe.load('dashboard/util') == safe.load('dashboard/util'))
    ok(safe.load('dashboard/util') == package.loaded['mh.dashboard/util'])
  end)

  local function account_items()
    return {
      { header = true, focusable = true, backend = 'claude', label = 'Claude' },
      { id = 'opus', value = 'opus', label = 'opus', backend = 'claude' },
      { header = true, focusable = true, backend = 'agy', label = 'AGY' },
      { id = 'gem', value = 'gem', label = 'gem', backend = 'agy' },
    }
  end

  local function account_groups()
    return {
      {
        backend = 'claude',
        selected_account = 'auto',
        accounts = {
          { name = 'a', priority = 1, enabled = true },
          { name = 'off', priority = 2, enabled = false },
          { name = 'b', priority = 3, enabled = true, exhausted = true, quota_hint = '5h 100%' },
        },
      },
      { backend = 'agy', selected_account = 'auto', accounts = {} },
    }
  end

  local function open_picker(extra)
    return picker.open(vim.tbl_extend('force', {
      title = 'model',
      backend = 'claude',
      items = account_items(),
      groups = account_groups(),
    }, extra or {}))
  end

  test('picker: headers are focusable and cycle auto -> a -> b -> auto, skipping disabled', function()
    local p = open_picker()
    eq(p.index, 2)
    press('j')
    eq(p.index, 3, 'j did not land on the next header')
    press('k')
    press('k')
    eq(p.index, 1)
    press('l')
    eq(p.pending.claude, 'a')
    press('l')
    eq(p.pending.claude, 'b')
    local text = buffer_text(p.list_buf)
    ok(find(text, 'b*'), text)
    ok(find(text, '⚠'), 'exhausted account is not marked: ' .. text)
    press('l')
    eq(p.pending.claude, nil)
    press('h')
    eq(p.pending.claude, 'b')
    picker.cancel(p)
    tick()
  end)

  test('picker: <CR> on a header emits the account, on a model the model plus pending account', function()
    local metas = {}
    local function on_select(_, _, _, meta)
      metas[#metas + 1] = meta
    end
    local p = open_picker({ on_select = on_select })
    press('k')
    press('l')
    press('<CR>')
    eq(metas[1].kind, 'account')
    eq(metas[1].backend, 'claude')
    eq(metas[1].account, 'a')
    tick()

    p = open_picker({ on_select = on_select })
    picker.set_account(p, 'claude', 'a')
    press('<CR>')
    eq(metas[2].kind, 'model')
    eq(metas[2].model, 'opus')
    eq(metas[2].account, 'a')
    tick()
  end)

  test('picker: closing the window cancels exactly once', function()
    local cancels = 0
    local p = open_picker({
      on_cancel = function()
        cancels = cancels + 1
      end,
    })
    vim.api.nvim_win_close(p.list_win, true)
    tick()
    picker.cancel(p)
    eq(cancels, 1)
    ok(p.closed)
  end)

  test('picker: nil and non-table input is tolerated; filtering keeps matching headers', function()
    local model = safe.load('picker/model')
    eq(model.normalize(nil), nil)
    eq(model.normalize(1), nil)
    eq(picker.filter(nil, ''), {})
    eq(#picker.filter({ 1, 'x' }, ''), 1)
    local out = picker.filter(account_items(), 'claude', model.index_groups(account_groups()))
    eq(out[1].header, true)
    eq(out[1].item.backend, 'claude')
    local p = picker.open(nil)
    ok(p)
    picker.cancel(p)
    tick()
  end)

  test('picker: r refreshes the quota badge', function()
    local p = open_picker({
      on_refresh_accounts = function(backend, cb)
        eq(backend, 'claude')
        cb({ accounts = { { name = 'a', enabled = true, quota_hint = '5h 7%' } }, auto_target = 'a' })
      end,
    })
    press('k')
    press('r')
    ok(not find(buffer_text(p.list_buf), '5h 7%'), 'list header should not overflow with quota hint')
    ok(find(buffer_text(p.preview_buf), '5h 7%'), buffer_text(p.preview_buf))
    picker.cancel(p)
    tick()
  end)

  local settings_model = safe.load('dashboard/settings_model')

  local function mock_view(values, rev)
    local function spec(key, section, kind, default, extra)
      return vim.tbl_extend('force', {
        key = key,
        section = section,
        label = 'L-' .. key,
        help = 'H-' .. key,
        kind = kind,
        default = default,
        applies = 'live',
        read_only = false,
      }, extra or {})
    end
    return {
      rev = rev or 'r1',
      values = vim.tbl_extend('force', {
        show_thoughts = false,
        account_strategy = 'failover',
        compact_stale_ttl_secs = 3600,
        locked = true,
      }, values or {}),
      schema = {
        spec('show_thoughts', 'View', { kind = 'bool' }, false),
        spec('account_strategy', 'Accounts', { kind = 'enum', options = { 'failover', 'round_robin' } }, 'failover'),
        spec('compact_stale_ttl_secs', 'Context', { kind = 'int', min = 0, max = 86400, step = 300 }, 3600, {
          applies = 'next_session',
        }),
        spec('locked', 'Context', { kind = 'bool' }, false, { read_only = true }),
      },
    }
  end

  test('settings_model: rows, enum cycling and int validation', function()
    local rows = settings_model.build_rows(mock_view())
    eq(rows[1], { type = 'section', title = 'View' })
    eq(rows[2].key, 'show_thoughts')
    eq(rows[2].value, false)
    local enum = settings_model.find(mock_view(), 'account_strategy').field
    eq(settings_model.cycle_enum(enum, 'failover', 1), 'round_robin')
    eq(settings_model.cycle_enum(enum, 'failover', -1), 'round_robin')
    eq(settings_model.cycle_enum(enum, 'unknown', 1), 'failover')
    local int = settings_model.find(mock_view(), 'compact_stale_ttl_secs').field
    eq({ settings_model.validate_int(int, ' 600 ') }, { true, 600 })
    for _, bad in ipairs({ 'x', '', '1.5', '-300', '601', '86700' }) do
      eq(settings_model.validate_int(int, bad), false, 'accepted ' .. bad)
    end
  end)

  test('settings_model: fallback offers only auto for backend and reasoning', function()
    ok(settings_model.find(nil, 'skills_repo'), 'fallback schema is missing')
    ok(not settings_model.is_loaded(nil))
    for _, key in ipairs({ 'default_backend', 'default_reasoning' }) do
      local row = settings_model.find(nil, key)
      eq(row.field.kind.options, { 'auto' })
      eq(row.value, 'auto')
      eq(settings_model.cycle_enum(row.field, row.value, 1), 'auto')
    end
  end)

  test('settings_model: fallback defaults match S9 schema', function()
    local strategy = settings_model.find(nil, 'account_strategy')
    eq(strategy.field.default, 'cache_robin')
    eq(strategy.value, 'cache_robin')
    local ttl = settings_model.find(nil, 'compact_stale_ttl_secs')
    eq(ttl.field.default, 172800)
    eq(ttl.value, 172800)
    eq(ttl.field.kind.min, 0)
    eq(ttl.field.kind.max, 604800)
    eq(ttl.field.kind.step, 300)
  end)

  test('settings_model: backend and reasoning choices come from the bridge', function()
    local view = { rev = 'r1', values = {}, schema = {} }
    for key, option in pairs({ default_backend = 'new-provider', default_reasoning = 'new-level' }) do
      view.schema[#view.schema + 1] = {
        key = key,
        section = 'Model',
        kind = { kind = 'enum', options = { 'auto', option } },
        default = 'auto',
      }
      view.values[key] = option
    end
    ok(settings_model.is_loaded(view))
    for _, spec in ipairs(view.schema) do
      local row = settings_model.find(view, spec.key)
      eq(row.field.kind.options, spec.kind.options)
      eq(row.value, view.values[spec.key])
      eq(settings_model.cycle_enum(row.field, 'auto', 1), row.value)
      eq(settings_model.cycle_enum(row.field, row.value, 1), 'auto')
    end
  end)

  -- Opens the Settings tab against a mock bridge; `respond` answers updates.
  local function with_settings(body)
    local mh = _G.mini_harness
    if mh.dashboard.is_open() then
      mh.dashboard.close()
    end
    local env = { view = mock_view(), updates = {}, gets = 0, notices = {} }
    local old_request, old_notify, old_input = mh.rpc.request, vim.notify, vim.ui.input
    mh.rpc.request = function(method, params, cb)
      if method == 'settings/get' then
        env.gets = env.gets + 1
        cb(nil, env.view)
      elseif method == 'settings/update' then
        env.updates[#env.updates + 1] = params
        if env.respond then
          env.respond(params, cb)
        end
      end
    end
    vim.notify = function(msg)
      env.notices[#env.notices + 1] = tostring(msg)
    end
    local ok_test, err = pcall(function()
      mh.open_dashboard(7)
      env.buf = vim.api.nvim_get_current_buf()
      env.go = function(key)
        for row, items in pairs(require('volt.state')[env.buf].clickables) do
          for _, item in ipairs(items) do
            if type(item.actions) == 'table' and item.actions.setting_key == key then
              vim.api.nvim_win_set_cursor(0, { row, item.col_start })
              return
            end
          end
        end
        error('no settings row for ' .. key)
      end
      body(env)
    end)
    if mh.dashboard.is_open() then
      mh.dashboard.close()
    end
    mh.rpc.request, vim.notify, vim.ui.input = old_request, old_notify, old_input
    ok(ok_test, err)
  end

  test('settings tab: renders the schema and edits bool, enum and int fields', function()
    with_settings(function(env)
      local text = screen_text(env.buf)
      ok(find(text, 'L-show_thoughts'), text)
      ok(find(text, '⟳'), 'next_session marker is missing')

      env.respond = function(params, cb)
        env.view = mock_view({ [params.key] = params.value }, params.rev .. 'x')
        cb(nil, env.view)
      end
      env.go('show_thoughts')
      press('<CR>')
      eq(env.updates[1], { key = 'show_thoughts', value = true, rev = 'r1' })
      env.go('account_strategy')
      press('l')
      eq(env.updates[2], { key = 'account_strategy', value = 'round_robin', rev = 'r1x' })

      vim.ui.input = function(_, on_confirm)
        on_confirm('600')
      end
      env.go('compact_stale_ttl_secs')
      press('i')
      eq(env.updates[3].value, 600)
      vim.ui.input = function(_, on_confirm)
        on_confirm('601')
      end
      env.go('compact_stale_ttl_secs')
      press('<CR>')
      eq(#env.updates, 3, 'out-of-range int must not send an RPC')

      env.go('show_thoughts')
      press('?')
      ok(find(screen_text(env.buf), 'H-show_thoughts'), 'help is not shown')
    end)
  end)

  test('settings tab: pending marker, error rollback, stale reload and read_only', function()
    with_settings(function(env)
      local answer
      env.respond = function(_, cb)
        answer = cb
      end
      env.go('show_thoughts')
      press('<CR>')
      ok(find(screen_text(env.buf), '…'), 'in-flight marker is missing')
      answer({ code = -1, message = 'boom' })
      ok(find(screen_text(env.buf), '☐ off'), 'value was not rolled back')
      ok(find(table.concat(env.notices, '\n'), 'boom'), 'error was not reported')
      eq(env.gets, 1)

      env.go('show_thoughts')
      press('<CR>')
      answer({ code = -2, message = 'stale: settings.json changed on disk' })
      eq(env.gets, 2, 'stale did not reload')

      local sent = #env.updates
      env.go('locked')
      press('<CR>')
      press('r')
      eq(#env.updates, sent, 'read_only field was written')

      env.go('account_strategy')
      press('r')
      eq(env.updates[#env.updates].value, 'failover')
      press('R')
      eq(env.gets, 3)
    end)
  end)

  test('dashboard: menu items open their targets and - returns to the menu', function()
    local mh = _G.mini_harness
    local dashboard = mh.dashboard
    if dashboard.is_open() then
      dashboard.close()
    end
    local menu = safe.load('dashboard/menu')
    local old_request, old_submit = mh.rpc.request, mh.rpc.repl_submit
    local methods, submitted = {}, {}
    mh.rpc.request = function(method)
      methods[#methods + 1] = method
    end
    mh.rpc.repl_submit = function(_, text)
      submitted[#submitted + 1] = text
    end

    local ok_test, err = pcall(function()
      local expected = { overview = 8, fleet = 2, main = 3, projects = 4, accounts = 5, security = 6, settings = 7 }
      mh.open_dashboard()
      eq(dashboard.active_tab(), 1)
      for _, item in ipairs(menu.ITEMS) do
        if item.action.tab then
          press(item.key)
          eq(dashboard.active_tab(), expected[item.action.tab], 'menu key ' .. item.key)
          press('-')
          eq(dashboard.active_tab(), 1, '- did not return from ' .. item.label)
        end
      end
      eq(dashboard.switch_tab('overview'), 8)
      eq(dashboard.switch_tab('menu'), 1)

      press('M')
      ok(not dashboard.is_open())
      eq(submitted, { '/model' })
      tick()

      mh.open_dashboard()
      press('h')
      ok(vim.tbl_contains(methods, 'sessions/list'), 'h did not request sessions')
      tick()

      mh.open_dashboard()
      press('c')
      tick()
      ok(mh.palette.is_open(), 'c did not open the palette')
      eq(vim.bo.filetype, 'mh_palette', 'closing the dashboard stole the palette focus')
      mh.palette.close()
    end)

    if dashboard.is_open() then
      dashboard.close()
    end
    mh.rpc.request, mh.rpc.repl_submit = old_request, old_submit
    pcall(vim.cmd, 'stopinsert')
    ok(ok_test, err)
  end)

  test('dashboard/main: mode picker lists full-auto, highlights ExRed, and sends confirm string', function()
    local main_tab = safe.load('dashboard/main')
    local old_confirm, old_input, old_notify = vim.fn.confirm, vim.fn.input, vim.notify
    local rpcs, notices, confirm_prompts = {}, {}, {}
    local function make_ctx(mode)
      return {
        state = {
          snapshot = {
            panels = {
              main_config = {
                config = { approval_mode = mode or 'ask', backend = 'claude', model = 'sonnet' },
              },
            },
          },
        },
        ui = {
          separator = function()
            return { { '' } }
          end,
          table = function(tbl)
            return tbl
          end,
        },
        admin = function(method, params)
          rpcs[#rpcs + 1] = { method = method, params = params }
        end,
      }
    end

    vim.notify = function(msg, level)
      notices[#notices + 1] = { msg = tostring(msg), level = level }
    end

    local ok_test, err = pcall(function()
      local sections = main_tab.build_main_sections(80, make_ctx('full-auto').state, make_ctx('full-auto'))
      local status_lines = sections[1].lines()
      local found_red = false
      for _, row in ipairs(status_lines) do
        if row[1] == 'Approval Mode' and row[2] and row[2][1] then
          eq(row[2][1][1], 'full-auto')
          eq(row[2][1][2], 'ExRed')
          found_red = true
        end
      end
      ok(found_red, 'full-auto approval mode row was not highlighted with ExRed')

      local step = 0
      vim.fn.confirm = function(msg, buttons)
        step = step + 1
        confirm_prompts[#confirm_prompts + 1] = { msg = msg, buttons = buttons }
        if step == 1 then
          return 4
        end
        return 2
      end
      main_tab.keys.m(make_ctx('ask'))
      eq(#rpcs, 0, 'cancelled confirmation must not send admin/main_mode_set')
      ok(find(confirm_prompts[1].buttons, 'full-auto'), 'picker missing full-auto entry')
      ok(find(confirm_prompts[2].msg, 'DANGER'), 'full-auto confirmation missing DANGER warning')

      step = 0
      vim.fn.confirm = function()
        step = step + 1
        return step == 1 and 4 or 1
      end
      vim.fn.input = function()
        return 'auto-all'
      end
      main_tab.keys.m(make_ctx('ask'))
      eq(#rpcs, 0, 'mismatched typed confirmation must not send RPC')
      ok(#notices > 0 and notices[#notices].level == vim.log.levels.WARN, 'expected WARN notify on abort')

      step = 0
      vim.fn.input = function()
        return 'full-auto'
      end
      main_tab.keys.m(make_ctx('ask'))
      eq(#rpcs, 1)
      eq(rpcs[1].method, 'admin/main_mode_set')
      eq(rpcs[1].params, { mode = 'full-auto', confirm = 'full-auto' })

      step = 0
      vim.fn.confirm = function()
        step = step + 1
        return step == 1 and 3 or 1
      end
      vim.fn.input = function()
        return 'auto-all'
      end
      main_tab.keys.m(make_ctx('ask'))
      eq(#rpcs, 2)
      eq(rpcs[2].params, { mode = 'auto-all', confirm = 'auto-all' })

      step = 0
      vim.fn.confirm = function()
        step = step + 1
        return step == 1 and 2 or 1
      end
      main_tab.keys.m(make_ctx('ask'))
      eq(#rpcs, 3)
      eq(rpcs[3].params, { mode = 'auto-safe' })
    end)

    vim.fn.confirm, vim.fn.input, vim.notify = old_confirm, old_input, old_notify
    ok(ok_test, err)
  end)

  test('dashboard: renders when volt.events is unavailable', function()
    local old_loaded, old_preload = package.loaded['volt.events'], package.preload['volt.events']
    package.loaded['volt.events'] = nil
    package.preload['volt.events'] = function()
      error('volt.events is absent')
    end
    local ok_test, err = pcall(function()
      local fresh = dofile(root .. '/volt_dashboard.lua')
      ok(fresh.open({}), 'dashboard did not open')
      ok(#screen_text(vim.api.nvim_get_current_buf()) > 0)
      press('q')
      ok(not fresh.is_open(), 'q did not close the dashboard')
      tick()
    end)
    package.loaded['volt.events'], package.preload['volt.events'] = old_loaded, old_preload
    ok(ok_test, err)
  end)
end

-- Markdown file:// links, readonly tabpage viewer & confirmation-gated edit --
do
  local safe = package.loaded['mh.safe']
  local file_link = safe.load('file_link')
  local uv = vim.uv or vim.loop

  test('file_link: parses single, range, bare, %20, multi-link lines, cursor lookup, and renders chat extmarks', function()
    local mh, tab, cwin = layout()
    local cbuf = mh.chat.get(tab)
    mh.chat.clear(tab)
    vim.api.nvim_set_current_win(cwin)

    local line = 'See [roles.rs](file:///tmp/my%20dir/roles.rs#L16-L49), '
      .. '[init.lua](file:///tmp/init.lua#L16), '
      .. '[bare.txt](file:///tmp/bare.txt) and '
      .. '[web](https://example.com/ignored).'
    local links = file_link.parse_line(line)
    eq(#links, 3)

    eq(links[1].label, 'roles.rs')
    eq(links[1].path, '/tmp/my dir/roles.rs')
    eq(links[1].line, 16)
    eq(links[1].end_line, 49)

    eq(links[2].label, 'init.lua')
    eq(links[2].path, '/tmp/init.lua')
    eq(links[2].line, 16)
    eq(links[2].end_line, nil)

    eq(links[3].label, 'bare.txt')
    eq(links[3].path, '/tmp/bare.txt')
    eq(links[3].line, nil)
    eq(links[3].end_line, nil)

    -- Hit testing by 0-based byte column (exact boundaries).
    eq(file_link.link_at(line, links[1].col_start - 1), nil)
    eq(file_link.link_at(line, links[1].col_start).label, 'roles.rs')
    eq(file_link.link_at(line, links[1].col_end - 1).label, 'roles.rs')
    eq(file_link.link_at(line, links[1].col_end), nil)
    eq(file_link.link_at(line, links[2].col_start + 2).label, 'init.lua')
    eq(file_link.link_at(line, links[3].col_rbracket).label, 'bare.txt')

    -- Adjacent links and unclosed `[` earlier on line.
    local tricky = 'arr[i and [a](file:///tmp/a.lua#L1)[b](file:///tmp/b.lua#L2)'
    local tlinks = file_link.parse_line(tricky)
    eq(#tlinks, 2)
    eq(tlinks[1].label, 'a')
    eq(tlinks[2].label, 'b')
    eq(file_link.link_at(tricky, tlinks[1].col_end).label, 'b')

    -- Chat rendering: extmarks conceal URI, highlight label, add inline line suffix,
    -- preserve underlying buffer text, and skip fenced code blocks.
    mh.chat.begin_block('fl_render', { kind = 'assistant' }, tab)
    mh.chat.append('fl_render', line .. '\n```markdown\n[code.lua](file:///tmp/code.lua#L1)\n```', tab)
    mh.chat.finish('fl_render', tab)

    local buf_lines = vim.api.nvim_buf_get_lines(cbuf, 0, -1, false)
    eq(buf_lines[1], line, 'underlying chat text must remain parseable')

    local ns = file_link.namespace()
    local marks = vim.api.nvim_buf_get_extmarks(cbuf, ns, 0, -1, { details = true })
    local hl_count, conceal_count, suffixes = 0, 0, {}
    for _, m in ipairs(marks) do
      eq(m[2], 0, 'fenced code block link should not receive conceal/link extmarks')
      local d = m[4]
      if d.hl_group == 'MhFileLink' then
        hl_count = hl_count + 1
      end
      if d.conceal == '' then
        conceal_count = conceal_count + 1
      end
      if d.virt_text and d.virt_text[1] then
        suffixes[#suffixes + 1] = d.virt_text[1][1]
      end
    end
    eq(hl_count, 3)
    eq(conceal_count, 3)
    eq(suffixes, { ':L16-L49', ':L16' })

    -- Cursor-under-link helper in chat window.
    vim.api.nvim_win_set_cursor(cwin, { 1, links[2].col_start + 1 })
    local under = file_link.link_at_cursor(cbuf, cwin)
    ok(under ~= nil)
    eq(under.label, 'init.lua')
    eq(under.line, 16)

    mh.chat.clear(tab)
  end)

  test('file_link: security denylist blocks accounts, credential paths, and symlinks to denied targets', function()
    local tmp = vim.fn.tempname()
    vim.fn.mkdir(tmp, 'p')
    local old_xdg = vim.env.XDG_DATA_HOME
    local old_state = vim.env.MINI_HARNESS_STATE_DIR
    local old_notify = vim.notify
    local notices = {}
    vim.notify = function(msg, level)
      notices[#notices + 1] = { msg = tostring(msg), level = level }
    end

    local ok_test, err = pcall(function()
      local custom_xdg = tmp .. '/xdg_data'
      local custom_state = tmp .. '/mh_state'
      local custom_accounts = tmp .. '/custom_accounts/mini_harness/accounts'
      vim.fn.mkdir(custom_xdg .. '/mini_harness/accounts', 'p')
      vim.fn.mkdir(custom_state .. '/accounts', 'p')
      vim.fn.mkdir(custom_accounts, 'p')
      vim.fn.mkdir(tmp .. '/.ssh', 'p')

      vim.env.XDG_DATA_HOME = custom_xdg
      vim.env.MINI_HARNESS_STATE_DIR = custom_state

      local real_cred = tmp .. '/.credentials.json'
      local real_tok = tmp .. '/admin.token'
      local real_ssh = tmp .. '/.ssh/id_test'
      local real_acct = custom_accounts .. '/alice.json'
      vim.fn.writefile({ '{"secret":"x"}' }, real_cred)
      vim.fn.writefile({ 'mht_secret' }, real_tok)
      vim.fn.writefile({ 'PRIVATE KEY' }, real_ssh)
      vim.fn.writefile({ '{"oauth":"x"}' }, real_acct)

      -- Symlink pointing to denied targets (and symlinked parent dir).
      local sym_cred = tmp .. '/harmless.txt'
      local sym_acct = tmp .. '/profile.json'
      local sym_ssh_dir = tmp .. '/ssh_alias'
      assert(uv.fs_symlink(real_cred, sym_cred))
      assert(uv.fs_symlink(real_acct, sym_acct))
      assert(uv.fs_symlink(tmp .. '/.ssh', sym_ssh_dir))

      local denied_paths = {
        (vim.env.HOME or '/home/user') .. '/.local/share/mini_harness/accounts/bob.json',
        custom_xdg .. '/mini_harness/accounts/x.json',
        custom_state .. '/accounts/y.json',
        real_acct,
        '/home/efe/.ssh/id_ed25519',
        '/home/efe/.gnupg/secring.gpg',
        '/home/efe/.aws/credentials',
        real_cred,
        real_tok,
        tmp .. '/ctl.token',
        tmp .. '/serve.toml',
        tmp .. '/secrets.json',
        tmp .. '/.env',
        tmp .. '/safe/../../' .. vim.fs.basename(tmp) .. '/.ssh/id_test',
        sym_cred,
        sym_acct,
        sym_ssh_dir .. '/id_test',
      }

      local tabs_before = #vim.api.nvim_list_tabpages()
      for _, p in ipairs(denied_paths) do
        local denied = file_link.is_denied(p)
        ok(denied, 'expected denylist match for ' .. p)
        eq(file_link.open_uri('file://' .. p), false, 'open_uri must refuse ' .. p)
      end
      eq(#vim.api.nvim_list_tabpages(), tabs_before, 'denied paths must never open a tabpage')
      ok(#notices >= #denied_paths)

      -- Benign file + benign symlink must not be denied.
      local benign = tmp .. '/benign.lua'
      local benign_link = tmp .. '/benign_link.lua'
      vim.fn.writefile({ 'return 1' }, benign)
      assert(uv.fs_symlink(benign, benign_link))
      eq(file_link.is_denied(benign), false)
      eq(file_link.is_denied(benign_link), false)
    end)

    vim.env.XDG_DATA_HOME = old_xdg
    vim.env.MINI_HARNESS_STATE_DIR = old_state
    vim.notify = old_notify
    vim.fn.delete(tmp, 'rf')
    ok(ok_test, err)
  end)

  test('chat: <CR>, gf, and mouse open file:// links in readonly tabpage with temporary highlight; non-links fall back', function()
    local mh, tab, cwin = layout()
    local cbuf = mh.chat.get(tab)
    mh.chat.clear(tab)
    vim.api.nvim_set_current_win(cwin)

    local ws = vim.fn.tempname()
    vim.fn.mkdir(ws, 'p')
    local target = ws .. '/sample.lua'
    local lines = {}
    for i = 1, 25 do
      lines[i] = ('local line_%02d = %d'):format(i, i)
    end
    vim.fn.writefile(lines, target)

    local old_ws = mh.chat.state(tab).workspace_root
    mh.chat.setup({ workspace_root = ws })
    file_link.setup({ workspace_root = ws, highlight_ms = 2500 })

    local ok_test, err = pcall(function()
      mh.chat.begin_block('fl_open', { kind = 'assistant' }, tab)
      local body = table.concat({
        'Range: [sample.lua](file://' .. target .. '#L12-L16)',
        'Single: [sample.lua](file://' .. target .. '#L7)',
        '<details>',
        '<summary>FoldMe</summary>',
        'hidden text',
        '</details>',
      }, '\n')
      mh.chat.append('fl_open', body, tab)
      mh.chat.finish('fl_open', tab)

      -- 1. <CR> on range link opens new tabpage readonly, jumps to L12, highlights L12..L16.
      local tabs_before = #vim.api.nvim_list_tabpages()
      local link1 = file_link.parse_line(vim.api.nvim_buf_get_lines(cbuf, 0, 1, false)[1])[1]
      vim.api.nvim_win_set_cursor(cwin, { 1, link1.col_start + 2 })
      press('<CR>')

      eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
      local ro_buf = vim.api.nvim_get_current_buf()
      local ro_win = vim.api.nvim_get_current_win()
      eq(vim.bo[ro_buf].readonly, true)
      eq(vim.bo[ro_buf].modifiable, false)
      eq(vim.b[ro_buf].mh_file_link_readonly, true)
      eq(vim.api.nvim_win_get_cursor(ro_win)[1], 12)
      ok(find(_G.MhTabline(), 'RO'), 'tabline should show RO marker: ' .. _G.MhTabline())
      ok(find(_G.MhWinbar(), '[RO]'), 'winbar should show [RO]: ' .. _G.MhWinbar())

      local tns = file_link.target_namespace()
      local hl_marks = vim.api.nvim_buf_get_extmarks(ro_buf, tns, 0, -1, { details = true })
      eq(#hl_marks, 5)
      eq(hl_marks[1][2], 11)
      eq(hl_marks[5][2], 15)
      eq(hl_marks[1][4].line_hl_group, 'MhFileLinkTarget')

      -- CursorMoved clears highlight immediately.
      vim.api.nvim_win_set_cursor(ro_win, { 18, 0 })
      vim.api.nvim_exec_autocmds('CursorMoved', { buffer = ro_buf })
      eq(#vim.api.nvim_buf_get_extmarks(ro_buf, tns, 0, -1, {}), 0, 'CursorMoved did not clear range highlight')

      -- q closes readonly tab and restores chat tab & window.
      press('q')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)
      eq(vim.api.nvim_get_current_tabpage(), tab)
      eq(vim.api.nvim_get_current_win(), cwin)

      -- 2. gf on single-line link #L7 + timer auto-clear.
      file_link.setup({ highlight_ms = 40 })
      local link2 = file_link.parse_line(vim.api.nvim_buf_get_lines(cbuf, 1, 2, false)[1])[1]
      vim.api.nvim_win_set_cursor(cwin, { 2, link2.col_start + 1 })
      press('gf')
      eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
      local ro_buf2 = vim.api.nvim_get_current_buf()
      eq(vim.api.nvim_win_get_cursor(0)[1], 7)
      eq(vim.bo[ro_buf2].modifiable, false)
      eq(vim.bo[ro_buf2].readonly, true)
      local hl_single = vim.api.nvim_buf_get_extmarks(ro_buf2, tns, 0, -1, {})
      eq(#hl_single, 1)
      eq(hl_single[1][2], 6)
      local cleared = vim.wait(250, function()
        return #vim.api.nvim_buf_get_extmarks(ro_buf2, tns, 0, -1, {}) == 0
      end, 15)
      ok(cleared, 'highlight timer did not clear target extmark')
      press('q')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      -- 3. <LeftMouse> and <2-LeftMouse> open link (headless cursor fallback).
      vim.api.nvim_set_current_win(cwin)
      vim.api.nvim_win_set_cursor(cwin, { 2, link2.col_start + 3 })
      press('<LeftMouse>')
      eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
      eq(vim.api.nvim_win_get_cursor(0)[1], 7)
      press('q')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      vim.api.nvim_set_current_win(cwin)
      vim.api.nvim_win_set_cursor(cwin, { 1, link1.col_start + 3 })
      press('<2-LeftMouse>')
      eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
      eq(vim.api.nvim_win_get_cursor(0)[1], 12)
      press('q')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      -- 4. Non-link <CR> on <details> still toggles fold cleanly.
      vim.api.nvim_set_current_win(cwin)
      vim.api.nvim_win_set_cursor(cwin, { 3, 0 })
      eq(vim.fn.foldclosed(3), 3)
      press('<CR>')
      eq(vim.fn.foldclosed(3), -1, 'non-link <CR> must still toggle folds')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)
    end)

    while #vim.api.nvim_list_tabpages() > 1 and vim.api.nvim_get_current_tabpage() ~= tab do
      pcall(vim.cmd, 'tabclose!')
    end
    mh.chat.setup({ workspace_root = old_ws or '' })
    file_link.setup({ workspace_root = old_ws or '', highlight_ms = 2500 })
    mh.chat.clear(tab)
    vim.fn.delete(ws, 'rf')
    ok(ok_test, err)
  end)

  test('file_link: e and :MhEditFile require confirmation and warn when outside workspace', function()
    local mh, tab = layout()
    local ws = vim.fn.tempname()
    local outside_dir = vim.fn.tempname()
    vim.fn.mkdir(ws, 'p')
    vim.fn.mkdir(outside_dir, 'p')

    local inside_file = ws .. '/inside.lua'
    local outside_file = outside_dir .. '/outside.lua'
    local symlink_out = ws .. '/link_out.lua'
    vim.fn.writefile({ 'local a = 1', 'local b = 2' }, inside_file)
    vim.fn.writefile({ 'local out = true' }, outside_file)
    assert(uv.fs_symlink(outside_file, symlink_out))

    local old_confirm = mh.confirm
    local old_ws = mh.chat.state(tab).workspace_root
    local old_notify = vim.notify
    vim.notify = function() end
    mh.chat.setup({ workspace_root = ws })
    file_link.setup({ workspace_root = ws })

    local ok_test, err = pcall(function()
      -- Inside workspace: cancel then accept via :MhEditFile.
      local prompts = {}
      mh.confirm = function(msg)
        prompts[#prompts + 1] = msg
        return false
      end
      ok(file_link.open_uri('file://' .. inside_file .. '#L2'))
      local in_buf = vim.api.nvim_get_current_buf()
      press('e')
      eq(#prompts, 1)
      ok(not find(prompts[1], 'OUTSIDE'), 'inside-workspace file must not trigger outside warning')
      eq(vim.bo[in_buf].modifiable, false)
      eq(vim.bo[in_buf].readonly, true)
      eq(vim.b[in_buf].mh_file_link_readonly, true)

      mh.confirm = function(msg)
        prompts[#prompts + 1] = msg
        return true
      end
      vim.cmd('MhEditFile')
      eq(vim.bo[in_buf].modifiable, true)
      eq(vim.bo[in_buf].readonly, false)
      eq(vim.b[in_buf].mh_file_link_readonly, false)
      ok(find(_G.MhTabline(), 'EDIT'), 'tabline should update to EDIT: ' .. _G.MhTabline())
      pcall(vim.cmd, 'tabclose!')

      -- Outside workspace (via symlink inside ws pointing outside): must include outside warning.
      prompts = {}
      mh.confirm = function(msg)
        prompts[#prompts + 1] = msg
        return false
      end
      ok(file_link.open_uri('file://' .. symlink_out .. '#L1'))
      local out_buf = vim.api.nvim_get_current_buf()
      vim.cmd('MhEditFile')
      eq(#prompts, 1)
      ok(find(prompts[1], 'OUTSIDE'), 'outside-workspace confirm missing OUTSIDE warning: ' .. prompts[1])
      ok(find(prompts[1], 'workspace'), 'outside-workspace confirm missing workspace context: ' .. prompts[1])
      eq(vim.bo[out_buf].modifiable, false)
      eq(vim.bo[out_buf].readonly, true)

      mh.confirm = function(msg)
        prompts[#prompts + 1] = msg
        return true
      end
      press('e')
      eq(vim.bo[out_buf].modifiable, true)
      eq(vim.bo[out_buf].readonly, false)
      eq(vim.b[out_buf].mh_file_link_readonly, false)
      pcall(vim.cmd, 'tabclose!')
    end)

    while #vim.api.nvim_list_tabpages() > 1 and vim.api.nvim_get_current_tabpage() ~= tab do
      pcall(vim.cmd, 'tabclose!')
    end
    mh.confirm = old_confirm
    vim.notify = old_notify
    mh.chat.setup({ workspace_root = old_ws or '' })
    file_link.setup({ workspace_root = old_ws or '' })
    vim.fn.delete(ws, 'rf')
    vim.fn.delete(outside_dir, 'rf')
    ok(ok_test, err)
  end)

  test('file_link: handles missing files, directories, unreadable files, non-file URIs, and invalid lines via safe.*', function()
    local mh, tab, cwin = layout()
    local tmp = vim.fn.tempname()
    vim.fn.mkdir(tmp, 'p')
    local short_file = tmp .. '/short.lua'
    vim.fn.writefile({ 'line 1', 'line 2', 'line 3' }, short_file)
    local locked_file = tmp .. '/locked.lua'
    vim.fn.writefile({ 'secret' }, locked_file)

    local old_notify = vim.notify
    local notices = {}
    vim.notify = function(msg, level)
      notices[#notices + 1] = { msg = tostring(msg), level = level }
    end

    local ok_test, err = pcall(function()
      local tabs_before = #vim.api.nvim_list_tabpages()

      -- Missing file
      eq(file_link.open_uri('file://' .. tmp .. '/missing_999.lua'), false)
      eq(#vim.api.nvim_list_tabpages(), tabs_before)
      ok(find(notices[#notices].msg, 'does not exist'), notices[#notices].msg)

      -- Directory
      eq(file_link.open_uri('file://' .. tmp), false)
      eq(#vim.api.nvim_list_tabpages(), tabs_before)
      ok(find(notices[#notices].msg, 'directory'), notices[#notices].msg)

      -- Non-file URI
      eq(file_link.open_uri('https://example.com/test.lua'), false)
      eq(file_link.open_uri('file://remotehost/etc/passwd'), false)
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      -- Invalid line specifiers
      eq(file_link.open_uri('file://' .. short_file .. '#L0'), false)
      eq(file_link.open_uri('file://' .. short_file .. '#Labc'), false)
      eq(file_link.open_uri('file://' .. short_file .. '#L10-L5'), false)
      eq(file_link.open({ path = short_file, line = -2 }), false)
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      -- Unreadable file (skip permission failure assertion when running as root UID 0)
      if uv.getuid() ~= 0 then
        uv.fs_chmod(locked_file, 0)
        eq(file_link.open_uri('file://' .. locked_file), false)
        eq(#vim.api.nvim_list_tabpages(), tabs_before)
        ok(find(notices[#notices].msg, 'cannot read'), notices[#notices].msg)
      end

      -- Out-of-bounds line clamps safely with a warning notice
      local count_before = #notices
      ok(file_link.open_uri('file://' .. short_file .. '#L9999'))
      eq(#vim.api.nvim_list_tabpages(), tabs_before + 1)
      eq(vim.api.nvim_win_get_cursor(0)[1], 3)
      ok(#notices > count_before and find(notices[#notices].msg, 'clamped'), 'expected clamp warning')
      pcall(vim.cmd, 'tabclose!')
      eq(#vim.api.nvim_list_tabpages(), tabs_before)

      -- :MhEditFile on chat buffer refuses safely and keeps chat read-only
      vim.api.nvim_set_current_tabpage(tab)
      vim.api.nvim_set_current_win(cwin)
      local cbuf = mh.chat.get(tab)
      vim.cmd('MhEditFile')
      eq(vim.bo[cbuf].modifiable, false)
      ok(find(notices[#notices].msg, 'not a file-link buffer'), notices[#notices].msg)
    end)

    pcall(uv.fs_chmod, locked_file, tonumber('644', 8))
    vim.notify = old_notify
    vim.fn.delete(tmp, 'rf')
    ok(ok_test, err)
  end)
end

test('chat: MCP tool title normalization, set_title, prefenced no double-wrap, and 1-line tool fold', function()
  local mh, tab, cwin = layout()
  mh.chat.clear(tab)
  vim.api.nvim_set_current_win(cwin)

  local samples = {
    { id = 'm1', title = 'MCP Tool ls', body = 'MCP Tool ls\n```\nCargo.toml\n```\n' },
    { id = 'm2', title = 'Run mcp_mini-harness_read', body = 'MCP Tool read\n```\nline1\n```\n' },
    { id = 'm3', title = 'mcp__mini-harness__edit', body = 'ok' },
  }
  for _, s in ipairs(samples) do
    mh.chat.begin_block(s.id, { kind = 'tool', title = s.title, prefenced = true }, tab)
    mh.chat.append(s.id, s.body, tab)
    mh.chat.finish(s.id, tab)
  end

  -- Prefenced tool block must NOT be double-wrapped in ````.
  local b1_text = mh.chat.block_text('m1', tab)
  eq(b1_text:find('````', 1, true), nil, 'prefenced tool must not get double backtick fence')
  ok(b1_text:find('```', 1, true) ~= nil, 'single fence preserved')

  -- Normalized tool group summary shows canonical tool names (not MCP/Run).
  local ranges = mh.chat.fold_ranges(tab)
  eq(#ranges, 1)
  eq(ranges[1].kind, 'tool_group')
  local gstart = ranges[1].start + 1
  eq(mh.chat.foldtext(gstart, 1), '▸ 3 tool calls (ls, read, edit)')
  -- Level-2 child foldtext shows normalized tool name and 1-line tool folds cleanly.
  eq(mh.chat.foldtext(ranges[1].children[1].start + 1, 2), '▸ tool · ls (5 lines)')
  eq(mh.chat.foldtext(ranges[1].children[3].start + 1, 2), '▸ tool · edit (1 line)')
  eq(vim.wo[cwin][0].foldminlines, 0)

  -- Dynamic set_title updates both child label and group summary.
  ok(mh.chat.set_title('m3', 'MCP Tool shell', tab))
  eq(mh.chat.foldtext(gstart, 1), '▸ 3 tool calls (ls, read, shell)')
  eq(mh.chat.foldtext(ranges[1].children[3].start + 1, 2), '▸ tool · shell (1 line)')
  mh.chat.clear(tab)
end)

test('chat: markdown extmark conceal hides **, *, `, ###, --- and fences while preserving code & links', function()
  local mh, tab, cwin = layout()
  local cbuf = mh.chat.get(tab)
  mh.chat.clear(tab)
  vim.api.nvim_set_current_win(cwin)

  local md_ns = vim.api.nvim_get_namespaces().mh_chat_md
  ok(md_ns ~= nil, 'mh_chat_md namespace must exist')

  mh.chat.begin_block('md1', { kind = 'assistant' }, tab)
  mh.chat.append('md1', table.concat({
    '### Başlık',
    'Bu **kalın**, *italik* ve `kod` metni.',
    '---',
    '**[chat.lua](file:///tmp/chat.lua#L10)**',
    '```lua',
    'local x = "**not_bold**"',
    '```',
  }, '\n'), tab)
  mh.chat.finish('md1', tab)

  local marks = vim.api.nvim_buf_get_extmarks(cbuf, md_ns, 0, -1, { details = true })
  local has_heading, has_bold, has_italic, has_code, has_hr, has_fence_close, code_line_marked =
    false, false, false, false, false, false, false
  for _, m in ipairs(marks) do
    local row, d = m[2], m[4]
    if row == 5 then
      code_line_marked = true
    end
    if d.hl_group == 'MhMdHeading' then has_heading = true end
    if d.hl_group == 'MhMdBold' then has_bold = true end
    if d.hl_group == 'MhMdItalic' then has_italic = true end
    if d.hl_group == 'MhMdInlineCode' then has_code = true end
    if row == 2 and d.conceal == '' and d.virt_text then has_hr = true end
    if row == 6 and d.conceal == '' and d.virt_text then has_fence_close = true end
  end
  ok(has_heading, 'expected MhMdHeading')
  ok(has_bold, 'expected MhMdBold')
  ok(has_italic, 'expected MhMdItalic')
  ok(has_code, 'expected MhMdInlineCode')
  ok(has_hr, 'expected concealed HR rule')
  ok(has_fence_close, 'expected concealed closing fence')
  eq(code_line_marked, false, 'markdown marks must not touch lines inside code fence')

  -- file_link extmarks still present on line 3 (**[chat.lua](file:///tmp/chat.lua#L10)**).
  local link_marks = vim.api.nvim_buf_get_extmarks(cbuf, mh.file_link.namespace(), { 3, 0 }, { 3, -1 }, { details = true })
  ok(#link_marks > 0, 'file_link extmarks must coexist with bold conceal')
  mh.chat.clear(tab)
end)

test('store & init: activity/update shows active tool and plan summary without noisy redraws', function()
  local mh, tab = layout()
  local tid = mh.tab_id(tab)
  mh.handlers['status/update']({ tab = tid, status = { busy = true } })
  mh.store.flush_now()
  mh.handlers['activity/update']({ tab = tid, tool = 'edit · chat.lua', plan = '1/3 Fix folding' })
  local txt = mh.store.activity_text(tab)
  ok(find(txt, 'edit · chat.lua'), txt)
  ok(find(txt, 'plan: 1/3 Fix folding'), txt)

  -- Identical update is a no-op (no dirty flag).
  mh.store.flush_now()
  mh.handlers['activity/update']({ tab = tid, tool = 'edit · chat.lua', plan = '1/3 Fix folding' })
  eq(mh.store.flush_now(), false, 'identical activity update must not trigger redraw')

  -- Turning idle clears active tool and plan.
  mh.handlers['status/update']({ tab = tid, status = { busy = false } })
  mh.store.flush_now()
  eq(mh.store.activity_text(tab), nil)
end)

test('init & prompt: queue popup (<Space>q) sends now or drops item, and prompt winbar reflects queue count', function()
  local mh, tab, _, pwin = layout()
  local tid = mh.tab_id(tab)
  local sent_now, dropped, submitted_now, cleared = {}, {}, {}, {}
  local old_send = mh.rpc.repl_queue_send_now
  local old_drop = mh.rpc.repl_queue_drop
  local old_submit_now = mh.rpc.repl_submit_now
  local old_clear = mh.rpc.repl_queue_clear
  mh.rpc.repl_queue_send_now = function(t, id) sent_now[#sent_now + 1] = { tab = t, id = id } end
  mh.rpc.repl_queue_drop = function(t, id) dropped[#dropped + 1] = { tab = t, id = id } end
  mh.rpc.repl_submit_now = function(t, text) submitted_now[#submitted_now + 1] = { tab = t, text = text } end
  mh.rpc.repl_queue_clear = function(t) cleared[#cleared + 1] = { tab = t } end

  local ok_run, err = pcall(function()
    mh.handlers['status/update']({
      tab = tid,
      status = {
        busy = true,
        queued = 2,
        queued_items = {
          { id = 11, text = 'first queued prompt' },
          { id = 12, text = 'second queued prompt' },
        },
      },
    })
    mh.store.flush_now()
    ok(find(vim.wo[pwin][0].winbar, 'Queue: 2'), vim.wo[pwin][0].winbar)
    ok(find(_G.MhStatusline(), 'Q:2'), _G.MhStatusline())

    -- Open queue popup, move to 2nd item, press <CR> to send now.
    ok(mh.open_queue(tab), 'open_queue should open popup')
    press('j')
    press('<CR>')
    eq(#sent_now, 1)
    eq(sent_now[1].id, 12)

    -- Re-open queue popup, press d to drop 1st item.
    ok(mh.open_queue(tab), 'open_queue should re-open')
    press('d')
    eq(#dropped, 1)
    eq(dropped[1].id, 11)
    press('q')

    -- :MhQueueClear clears the real queue through repl/queue_clear.
    ok(vim.api.nvim_get_commands({}).MhQueueClear ~= nil, 'missing :MhQueueClear')
    vim.cmd('MhQueueClear')
    eq(#cleared, 1)
    eq(cleared[1].tab, tid)

    -- Direct prompt submit_now calls repl_submit_now.
    local pbuf = mh.prompt.get(tab)
    mh.prompt.set_text(pbuf, 'urgent fix')
    ok(mh.prompt.submit_now(pbuf))
    eq(#submitted_now, 1)
    eq(submitted_now[1].text, 'urgent fix')

    -- Clearing queue restores default prompt winbar.
    mh.handlers['status/update']({ tab = tid, status = { busy = false, queued = 0, queued_items = {} } })
    mh.store.flush_now()
    eq(find(vim.wo[pwin][0].winbar, 'Queue:'), false)
    eq(find(_G.MhStatusline(), 'Q:'), false)
  end)

  mh.rpc.repl_queue_send_now = old_send
  mh.rpc.repl_queue_drop = old_drop
  mh.rpc.repl_submit_now = old_submit_now
  mh.rpc.repl_queue_clear = old_clear
  ok(ok_run, err)
end)

test('init: :MhSteer and <C-CR> steer the running turn', function()
  local mh, tab, _, pwin = layout()
  local tid = mh.tab_id(tab)
  ok(vim.api.nvim_get_commands({}).MhSteer ~= nil, 'missing :MhSteer')
  local steered = {}
  local old_steer = mh.rpc.repl_steer
  mh.rpc.repl_steer = function(t, text)
    steered[#steered + 1] = { tab = t, text = text }
  end

  local ok_run, err = pcall(function()
    vim.cmd('MhSteer stop now')
    eq(#steered, 1)
    eq(steered[1].tab, tid)
    eq(steered[1].text, 'stop now')

    ok(vim.fn.maparg('<C-CR>', 'i') ~= '', 'missing insert <C-CR> steer keymap')
    ok(vim.fn.maparg('<CR>', 'n') ~= '', 'missing normal <CR> queue keymap')
    local pbuf = mh.prompt.get(tab)
    mh.prompt.set_text(pbuf, 'steer me')
    ok(mh.prompt.submit_steer(pbuf))
    eq(#steered, 2)
    eq(steered[2].tab, tid)
    eq(steered[2].text, 'steer me')
  end)

  mh.rpc.repl_steer = old_steer
  vim.api.nvim_set_current_win(pwin)
  ok(ok_run, err)
end)

print(('\n%d tests, %d failed'):format(total, failed))
io.stdout:flush()
vim.fn.delete(state_home, 'rf')
if failed > 0 then
  os.exit(1)
end
os.exit(0)
