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
local rpc = load('rpc')
local diff = load('diff')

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
  local loaded, err = pcall(load, 'init')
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
  ok(find(vim.o.winbar, 'MhWinbar'))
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

  for _, lhs in ipairs({ '<Space>1', '<Space>2', '<Space>3', '<Space>4', '<Space>5', '<Space>6', '<Space>b', '<Space>n', '<Space>x', '<Space>r', '<Space>?', 'gt', 'gT' }) do
    ok(vim.fn.maparg(lhs, 'n') ~= '', 'missing keymap ' .. lhs)
  end
end)

print(('\n%d tests, %d failed'):format(total, failed))
io.stdout:flush()
if failed > 0 then
  os.exit(1)
end
os.exit(0)
