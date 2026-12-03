-- Zero-plugin headless test runner for the native Neovim UI modules.
--
--   nvim --headless -u NONE -l crates/client/nvim/tests/run.lua
local this = debug.getinfo(1, 'S').source:sub(2)
local tests_dir = vim.fs.dirname(this)
local root = vim.fs.dirname(tests_dir)

local function load(name)
  local path = root .. '/' .. name .. '.lua'
  local chunk = assert(loadfile(path), 'missing module: ' .. path)
  local mod = chunk()
  package.loaded['mh.' .. name] = mod
  return mod
end

local chat = load('chat')
local prompt = load('prompt')
local picker = load('picker')
local debug_log = load('debug')
local cast = load('cast')
local shell = load('shell')
local sidebar = load('sidebar')
local health = load('health')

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
  eq(#sidebar.PANELS, 6)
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

print(('\n%d tests, %d failed'):format(total, failed))
io.stdout:flush()
if failed > 0 then
  os.exit(1)
end
os.exit(0)
