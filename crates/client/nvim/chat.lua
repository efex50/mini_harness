-- Native read-only chat buffer (`mh_chat`) for the mini-harness Neovim UI.
--
-- One buffer per tabpage. Blocks are addressed by a stable `BlockId` and tracked
-- with extmarks, so streaming a delta is a single `nvim_buf_set_text` call.
local M = {}

local plugin_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(plugin_dir .. '/safe.lua')
package.loaded['mh.safe'] = safe
local file_link = safe.load('file_link')

local ns = vim.api.nvim_create_namespace('mh_chat')
local activity_ns = vim.api.nvim_create_namespace('mh_chat_activity')
local code_ns = vim.api.nvim_create_namespace('mh_chat_code')
local md_ns = vim.api.nvim_create_namespace('mh_chat_md')
local states = {}
local config = { workspace_root = nil, on_focus_prompt = nil }
local MAX_FILE = 50 * 1024 * 1024

local function ensure_md_highlights()
  pcall(vim.api.nvim_set_hl, 0, 'MhMdBold', { bold = true, default = true })
  pcall(vim.api.nvim_set_hl, 0, 'MhMdItalic', { italic = true, default = true })
  pcall(vim.api.nvim_set_hl, 0, 'MhMdHeading', { link = 'Title', default = true })
  pcall(vim.api.nvim_set_hl, 0, 'MhMdInlineCode', { link = 'String', default = true })
  pcall(vim.api.nvim_set_hl, 0, 'MhMdRule', { link = 'Comment', default = true })
  pcall(vim.api.nvim_set_hl, 0, 'MhMdFence', { link = 'Comment', default = true })
end
ensure_md_highlights()

local function uv()
  return vim.uv or vim.loop
end

local function notify(msg, level)
  vim.notify('mini-harness: ' .. msg, level or vim.log.levels.WARN)
end

-- Split without dropping empty trailing lines (a trailing newline is data).
local function split_lines(text)
  if text == '' then
    return { '' }
  end
  local lines = {}
  for line in (text .. '\n'):gmatch('(.-)\n') do
    lines[#lines + 1] = line
  end
  return lines
end

local function state_by_buf(buf)
  for _, st in pairs(states) do
    if st.buf == buf then
      return st
    end
  end
end

local function current_state()
  return states[vim.api.nvim_get_current_tabpage()] or state_by_buf(vim.api.nvim_get_current_buf())
end

-- The chat buffer is read-only except inside this helper.
local function write(buf, fn)
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  vim.bo[buf].modifiable = true
  local ok, err = pcall(fn)
  vim.bo[buf].modifiable = false
  if not ok then
    error(err, 0)
  end
end

--- Display options for every window showing a chat buffer.
function M.decorate(win)
  pcall(function()
    local wo = vim.wo[win][0]
    wo.wrap = true
    wo.linebreak = true
    wo.breakindent = true
    if vim.fn.has('nvim-0.10') == 1 then
      wo.smoothscroll = true
    end
  end)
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
  st = {
    tab = tab,
    buf = nil,
    blocks = {},
    order = {},
    fold_cache = {},
    -- Per window: default-open folds that were already opened once.
    opened = {},
    fold_dirty = true,
    has_content = false,
    workspace_root = config.workspace_root,
    stats = { set_text = 0, set_lines = 0, appends = 0 },
  }
  local buf = vim.api.nvim_create_buf(false, true)
  st.buf = buf
  vim.bo[buf].modifiable = false
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  -- A private filetype keeps user markdown LSPs away. Highlighting uses Vim's
  -- regex syntax: `--clean` has no treesitter parsers for most fenced
  -- languages, and vim.treesitter.start() would switch the regex engine off.
  vim.bo[buf].filetype = 'mh_chat'
  -- Neovim's bundled syntax/sh.vim runs `sil! delc ShFoldIfDoFor` before defining it,
  -- leaving a benign E184 in v:errmsg (localized under non-English locales). Preserve
  -- the prior v:errmsg when setting syntax succeeds.
  local prev_errmsg = vim.v.errmsg
  local ok_syn = pcall(function()
    vim.bo[buf].syntax = 'markdown'
  end)
  if ok_syn and vim.v.errmsg ~= prev_errmsg and vim.v.errmsg:find('ShFoldIfDoFor', 1, true) then
    vim.v.errmsg = prev_errmsg
  end
  -- markdownError paints every snake_case word in prose as an error.
  pcall(vim.api.nvim_buf_call, buf, function()
    vim.cmd('silent! syntax clear markdownError')
  end)
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://t%d/chat'):format(tab))
  vim.api.nvim_create_autocmd('BufWinEnter', {
    buffer = buf,
    callback = function()
      pcall(function()
        local wo = vim.wo[0][0]
        wo.conceallevel = 2
        wo.concealcursor = 'nc'
        wo.foldmethod = 'expr'
        wo.foldexpr = 'v:lua.MhChatFold(v:lnum)'
        wo.foldtext = 'v:lua.MhChatFoldText()'
        wo.fillchars = 'fold: '
        wo.foldenable = true
        wo.foldlevel = 0
        wo.foldminlines = 0
        wo.foldcolumn = '0'
      end)
      local win = vim.api.nvim_get_current_win()
      st.opened[win] = nil
      M.open_default_folds(st, win)
    end,
    desc = 'mini-harness chat folding',
  })
  vim.api.nvim_create_autocmd({ 'BufWinEnter', 'BufEnter' }, {
    buffer = buf,
    callback = function()
      for _, win in ipairs(vim.fn.win_findbuf(buf)) do
        M.decorate(win)
      end
    end,
    desc = 'mini-harness chat wrapping and scrolling',
  })
  for _, lhs in ipairs({ 'i', 'a', 'I', 'A', 'o', 'O' }) do
    vim.keymap.set('n', lhs, function()
      if config.on_focus_prompt then
        config.on_focus_prompt(vim.api.nvim_get_current_tabpage(), lhs)
      end
    end, { buffer = buf, silent = true, nowait = true, desc = 'write in the prompt' })
  end
  -- Move by screen line, so long wrapped messages scroll smoothly.
  for lhs, rhs in pairs({
    j = 'gj',
    k = 'gk',
    ['<Down>'] = 'g<Down>',
    ['<Up>'] = 'g<Up>',
    ['0'] = 'g0',
    ['$'] = 'g$',
  }) do
    vim.keymap.set({ 'n', 'x' }, lhs, rhs, { buffer = buf, silent = true, desc = 'move by screen line' })
  end
  vim.keymap.set('n', '<CR>', safe.wrap(function()
    local row = vim.api.nvim_win_get_cursor(0)[1]
    if vim.fn.foldclosed(row) == -1 then
      local link = file_link.link_at_cursor(buf, 0)
      if link then
        file_link.open(link, { workspace_root = st.workspace_root or config.workspace_root })
        return
      end
    end
    if M.fold_at_cursor(st) then
      if vim.fn.foldclosed(row) ~= -1 then
        pcall(vim.cmd, 'normal! zo')
      else
        pcall(vim.cmd, 'normal! zc')
      end
    end
  end, 'chat <CR>'), { buffer = buf, silent = true, nowait = true, desc = 'open file link or toggle fold' })
  vim.keymap.set('n', '<S-CR>', safe.wrap(function()
    if M.fold_at_cursor(st) then
      pcall(vim.cmd, 'normal! zC')
    end
  end, 'chat <S-CR>'), { buffer = buf, silent = true, nowait = true, desc = 'collapse enclosing fold group' })
  vim.keymap.set('n', 'gf', safe.wrap(function()
    M.gf(nil, st)
  end, 'chat gf'), { buffer = buf, silent = true, nowait = true, desc = 'open file link or workspace file' })
  local function on_mouse(is_double)
    local win = vim.api.nvim_get_current_win()
    local ok_m, pos = pcall(vim.fn.getmousepos)
    local row, col, from_mouse = nil, nil, false
    if ok_m and type(pos) == 'table'
      and tonumber(pos.winid) == win
      and tonumber(pos.line) and pos.line >= 1
      and tonumber(pos.column) and pos.column >= 1 then
      row = pos.line
      col = pos.column - 1
      from_mouse = true
    else
      local cur = vim.api.nvim_win_get_cursor(win)
      row, col = cur[1], cur[2]
    end
    if vim.api.nvim_win_get_buf(win) == buf and vim.fn.foldclosed(row) == -1 then
      local line = vim.api.nvim_buf_get_lines(buf, row - 1, row, false)[1]
      local link = line and file_link.link_at(line, col)
      if link then
        if from_mouse then
          safe.set_cursor(win, { row, col })
        end
        file_link.open(link, { workspace_root = st.workspace_root or config.workspace_root })
        return
      end
    end
    if from_mouse then
      safe.set_cursor(win, { row, col })
      if is_double and M.fold_at_cursor(st) then
        if vim.fn.foldclosed(row) ~= -1 then
          pcall(vim.cmd, 'normal! zo')
        else
          pcall(vim.cmd, 'normal! zc')
        end
      end
    elseif ok_m and type(pos) == 'table'
      and tonumber(pos.winid) and pos.winid ~= 0 and pos.winid ~= win
      and safe.win_ok(pos.winid) then
      pcall(vim.api.nvim_set_current_win, pos.winid)
      if tonumber(pos.line) and pos.line >= 1 and tonumber(pos.column) and pos.column >= 1 then
        safe.set_cursor(pos.winid, { pos.line, pos.column - 1 })
      end
    end
  end
  vim.keymap.set('n', '<LeftMouse>', safe.wrap(function()
    on_mouse(false)
  end, 'chat click'), { buffer = buf, silent = true, nowait = true, desc = 'open clicked file link' })
  vim.keymap.set('n', '<2-LeftMouse>', safe.wrap(function()
    on_mouse(true)
  end, 'chat double click'), { buffer = buf, silent = true, nowait = true, desc = 'open clicked file link or toggle fold' })
  states[tab] = st
  return st
end

local function mark_pos(st, id)
  local pos = vim.api.nvim_buf_get_extmark_by_id(st.buf, ns, id, {})
  if not pos or #pos < 2 then
    return nil
  end
  return pos
end

local function bottom_windows(st)
  local count = vim.api.nvim_buf_line_count(st.buf)
  local wins = {}
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    local ok, cur = pcall(vim.api.nvim_win_get_cursor, win)
    if ok then
      local at_bottom = cur[1] >= count - 1
      if not at_bottom then
        local ok_fold, fend = pcall(vim.api.nvim_win_call, win, function()
          return vim.fn.foldclosedend(cur[1])
        end)
        if ok_fold and type(fend) == 'number' and fend >= count - 1 then
          at_bottom = true
        end
      end
      if at_bottom then
        wins[#wins + 1] = win
      end
    end
  end
  return wins
end

local function compute_bottom_topline(win, last, height)
  if type(vim.api.nvim_win_text_height) == 'function' then
    local ok_total, total = pcall(vim.api.nvim_win_text_height, win, { start_row = 0, end_row = last - 1 })
    if ok_total and type(total) == 'table' and type(total.all) == 'number' then
      if total.all <= height then
        return 1
      end
      local lo, hi, top = 1, last, last
      while lo <= hi do
        local mid = math.floor((lo + hi) / 2)
        local ok_m, mth = pcall(vim.api.nvim_win_text_height, win, { start_row = mid - 1, end_row = last - 1 })
        if not ok_m or type(mth) ~= 'table' or type(mth.all) ~= 'number' then
          return math.max(1, last - height + 1)
        end
        if mth.all <= height then
          top = mid
          hi = mid - 1
        else
          lo = mid + 1
        end
      end
      return top
    end
  end
  return math.max(1, last - height + 1)
end

local function follow_windows(st, wins)
  local ok_mode, mode = pcall(vim.api.nvim_get_mode)
  if ok_mode and type(mode) == 'table' and (mode.blocking or tostring(mode.mode or ''):sub(1, 2) == 'no') then
    return
  end
  local last = vim.api.nvim_buf_line_count(st.buf)
  local tail = vim.api.nvim_buf_get_lines(st.buf, last - 1, last, false)[1] or ''
  local col = math.max(#tail - 1, 0)
  for _, win in ipairs(wins) do
    if vim.api.nvim_win_is_valid(win) then
      pcall(vim.api.nvim_win_set_cursor, win, { last, col })
      local ok_h, win_h = pcall(vim.api.nvim_win_get_height, win)
      local info = vim.fn.getwininfo(win)[1]
      local height = (info and type(info.height) == 'number' and info.height > 0)
          and info.height
        or (ok_h and win_h or 0)
      if height > 0 then
        local top = compute_bottom_topline(win, last, height)
        pcall(vim.api.nvim_win_call, win, function()
          -- topfill keeps row 0's virt_lines_above header on screen.
          vim.fn.winrestview({ topline = top, topfill = top == 1 and 1 or nil })
        end)
      end
    end
  end
end

local resize_group = vim.api.nvim_create_augroup('mh_chat_resize', { clear = true })
vim.api.nvim_create_autocmd('WinResized', {
  group = resize_group,
  callback = function()
    local resized = {}
    if type(vim.v.event) == 'table' and type(vim.v.event.windows) == 'table' then
      for _, win in ipairs(vim.v.event.windows) do
        resized[win] = true
      end
    end
    for _, st in pairs(states) do
      if st.buf and vim.api.nvim_buf_is_valid(st.buf) then
        local wins = bottom_windows(st)
        if next(resized) ~= nil then
          local filtered = {}
          for _, win in ipairs(wins) do
            if resized[win] then
              filtered[#filtered + 1] = win
            end
          end
          wins = filtered
        end
        if #wins > 0 then
          follow_windows(st, wins)
        end
      end
    end
  end,
  desc = 'mini-harness chat keep bottom-pinned on window resize',
})

-- Left gravity pins the header to the block's first row: text streamed at that
-- position must land after the mark instead of pushing it down.
local function place_header(buf, row, col, virt_line, id)
  return vim.api.nvim_buf_set_extmark(buf, ns, row, col, {
    id = id,
    right_gravity = false,
    virt_lines_above = true,
    virt_lines = { virt_line },
  })
end

-- Opening fence: returns the fence run and its language ('' when unnamed).
local function fence_open(line)
  local run, info = line:match('^%s*(```+)([^`]*)$')
  if not run then
    run, info = line:match('^%s*(~~~+)(.*)$')
  end
  if run then
    return run, info:match('^%s*{?%.?([%w_+#%.%-]+)') or ''
  end
end

local function fence_closes(line, run)
  local close = line:match('^%s*(' .. run:sub(1, 1) .. '+)%s*$')
  return close ~= nil and #close >= #run
end

local function count_plain(text, pattern)
  local _, n = text:gsub(pattern, '')
  return n
end

local function summary_of(lines, first, last)
  local text = table.concat(lines, ' ', first, last)
  local summary = text:match('<[Ss][Uu][Mm][Mm][Aa][Rr][Yy][^>]*>(.-)</[Ss][Uu][Mm][Mm][Aa][Rr][Yy]>')
  if summary then
    summary = vim.trim((summary:gsub('<[^>]*>', ''):gsub('%s+', ' ')))
  end
  return (summary and summary ~= '') and summary or 'details'
end

-- Find <details> blocks and fenced code in a message. Rows are 0-based and
-- relative to the block. Only closed constructs fold; they never overlap
-- (the outermost one wins). `pills` lists every top-level or nested opening
-- fence so it can be framed while still streaming.
local function parse_regions(lines, code_folds)
  local regions, pills = {}, {}
  local fence, details
  for i, line in ipairs(lines) do
    if fence then
      if fence_closes(line, fence.run) then
        if code_folds and not details then
          regions[#regions + 1] = { kind = 'code', start = fence.row, ['end'] = i - 1, label = fence.lang, open = true }
        end
        fence = nil
      end
    else
      local run, lang = fence_open(line)
      if run then
        fence = { run = run, lang = lang, row = i - 1 }
        pills[#pills + 1] = { row = i - 1, lang = lang }
      else
        local tags = line:gsub('`[^`]*`', ''):lower()
        local first = tags:match('^%s*<details[%s>]') or tags:match('^%s*<details$')
        if details or first then
          if not details then
            local attrs = tags:match('^%s*<details([^>]*)') or ''
            details = { row = i - 1, depth = 0, open = (attrs .. ' '):match('%sopen[%s=]') ~= nil }
          end
          details.depth = details.depth
            + count_plain(tags, '<details%f[^%w]')
            - count_plain(tags, '</details%s*>')
          if details.depth <= 0 then
            if i - 1 > details.row then
              regions[#regions + 1] = {
                kind = 'details',
                start = details.row,
                ['end'] = i - 1,
                label = summary_of(lines, details.row + 1, i),
                open = details.open,
              }
            end
            details = nil
          end
        end
      end
    end
  end
  return regions, pills
end

local function drop_pills(st, block)
  for _, id in ipairs(block.pill_marks or {}) do
    pcall(vim.api.nvim_buf_del_extmark, st.buf, code_ns, id)
  end
  block.pill_marks, block.pill_sig = {}, ''
end

local function drop_links(st, block)
  local link_ns = file_link.namespace()
  for _, id in ipairs(block.link_marks or {}) do
    pcall(vim.api.nvim_buf_del_extmark, st.buf, link_ns, id)
  end
  block.link_marks, block.link_sig = {}, ''
end

local function drop_md(st, block)
  for _, id in ipairs(block.md_marks or {}) do
    pcall(vim.api.nvim_buf_del_extmark, st.buf, md_ns, id)
  end
  block.md_marks, block.md_sig = {}, ''
end

local function spans_overlap(spans, s, e)
  if not spans then
    return false
  end
  for _, sp in ipairs(spans) do
    if s < sp[2] and e > sp[1] then
      return true
    end
  end
  return false
end

local function is_hr_line(line)
  local trimmed = line:match('^%s*(.-)%s*$') or ''
  if #trimmed < 3 then
    return false
  end
  local ch = trimmed:sub(1, 1)
  if ch ~= '-' and ch ~= '*' and ch ~= '_' then
    return false
  end
  local n = 0
  for i = 1, #trimmed do
    local c = trimmed:sub(i, i)
    if c == ch then
      n = n + 1
    elseif c ~= ' ' and c ~= '\t' then
      return false
    end
  end
  return n >= 3
end

local function rescan_markdown(st, block, base_row, lines, link_map, rewritten)
  ensure_md_highlights()
  local sig_parts = {}
  local ops = {}

  if block.kind == 'tool' or block.kind == 'thought' then
    for i, line in ipairs(lines) do
      if line:match('^%s*```+%s*$') or line:match('^%s*~~~+%s*$') then
        local row = base_row + i - 1
        ops[#ops + 1] = { kind = 'fence_hide', row = row, len = #line }
        sig_parts[#sig_parts + 1] = ('fh:%d:%d'):format(row, #line)
      end
    end
  else
    local fence
    for i, line in ipairs(lines) do
      local row = base_row + i - 1
      if fence then
        if fence_closes(line, fence) then
          ops[#ops + 1] = { kind = 'fence_close', row = row, len = #line }
          sig_parts[#sig_parts + 1] = ('fc:%d:%d'):format(row, #line)
          fence = nil
        end
      else
        local run = fence_open(line)
        if run then
          fence = run
          ops[#ops + 1] = { kind = 'fence_open', row = row, len = #line }
          sig_parts[#sig_parts + 1] = ('fo:%d:%d'):format(row, #line)
        elseif is_hr_line(line) then
          ops[#ops + 1] = { kind = 'hr', row = row, len = #line }
          sig_parts[#sig_parts + 1] = ('hr:%d:%d'):format(row, #line)
        else
          local row_links = link_map and link_map[row] or nil
          local code_spans = {}
          -- Headings: conceal `#` prefix and style heading text.
          local h_lead, h_hashes, h_gap = line:match('^(%s*)(#+)([ \t]+)%S')
          if h_hashes and #h_hashes <= 6 then
            local cs = #h_lead
            local ce = cs + #h_hashes + #h_gap
            if not spans_overlap(row_links, cs, ce) then
              ops[#ops + 1] = { kind = 'conceal', row = row, cs = cs, ce = ce }
              ops[#ops + 1] = { kind = 'hl', row = row, cs = ce, ce = #line, hl = 'MhMdHeading' }
              sig_parts[#sig_parts + 1] = ('hd:%d:%d:%d'):format(row, cs, ce)
            end
          end

          -- Inline code `...`: conceal backticks and record spans so emphasis ignores code.
          local pos = 1
          while pos <= #line do
            local s, e = line:find('`[^`\n]+`', pos)
            if not s then
              break
            end
            local cs, ce = s - 1, e
            if not spans_overlap(row_links, cs, cs + 1) and not spans_overlap(row_links, ce - 1, ce) then
              code_spans[#code_spans + 1] = { cs, ce }
              ops[#ops + 1] = { kind = 'conceal', row = row, cs = cs, ce = cs + 1 }
              ops[#ops + 1] = { kind = 'conceal', row = row, cs = ce - 1, ce = ce }
              ops[#ops + 1] = { kind = 'hl', row = row, cs = cs + 1, ce = ce - 1, hl = 'MhMdInlineCode' }
              sig_parts[#sig_parts + 1] = ('ic:%d:%d:%d'):format(row, cs, ce)
            end
            pos = e + 1
          end

          -- Bold **...**: conceal ** delimiters and apply MhMdBold.
          local bold_spans = {}
          pos = 1
          while pos <= #line do
            local s = line:find('**', pos, true)
            if not s then
              break
            end
            local close = line:find('**', s + 2, true)
            if not close then
              break
            end
            local cs, ce = s - 1, close + 1
            local inner_s, inner_e = cs + 2, close - 1
            if inner_e > inner_s
              and not spans_overlap(code_spans, cs, cs + 2)
              and not spans_overlap(code_spans, close - 1, ce)
              and not spans_overlap(row_links, cs, cs + 2)
              and not spans_overlap(row_links, close - 1, ce)
            then
              bold_spans[#bold_spans + 1] = { cs, ce }
              ops[#ops + 1] = { kind = 'conceal', row = row, cs = cs, ce = cs + 2 }
              ops[#ops + 1] = { kind = 'conceal', row = row, cs = close - 1, ce = ce }
              ops[#ops + 1] = { kind = 'hl', row = row, cs = inner_s, ce = inner_e, hl = 'MhMdBold' }
              sig_parts[#sig_parts + 1] = ('bd:%d:%d:%d'):format(row, cs, ce)
              pos = close + 2
            else
              pos = s + 2
            end
          end

          -- Italic *...* (single *, not list bullet `* ` and not part of `**`).
          pos = 1
          while pos <= #line do
            local s = line:find('*', pos, true)
            if not s then
              break
            end
            local prev_c = s > 1 and line:sub(s - 1, s - 1) or ''
            local next_c = line:sub(s + 1, s + 1)
            if prev_c == '*' or next_c == '*' or next_c == '' or next_c == ' ' or next_c == '\t' then
              pos = s + 1
            else
              local close = line:find('*', s + 1, true)
              while close do
                local c_prev = line:sub(close - 1, close - 1)
                local c_next = line:sub(close + 1, close + 1)
                if c_next == '*' then
                  close = line:find('*', close + 2, true)
                elseif c_prev == ' ' or c_prev == '\t' then
                  close = line:find('*', close + 1, true)
                else
                  break
                end
              end
              if not close then
                break
              end
              local cs, ce = s - 1, close
              if ce - cs > 2
                and not spans_overlap(code_spans, cs, ce)
                and not spans_overlap(bold_spans, cs, cs + 1)
                and not spans_overlap(bold_spans, ce - 1, ce)
                and not spans_overlap(row_links, cs, cs + 1)
                and not spans_overlap(row_links, ce - 1, ce)
              then
                ops[#ops + 1] = { kind = 'conceal', row = row, cs = cs, ce = cs + 1 }
                ops[#ops + 1] = { kind = 'conceal', row = row, cs = ce - 1, ce = ce }
                ops[#ops + 1] = { kind = 'hl', row = row, cs = cs + 1, ce = ce - 1, hl = 'MhMdItalic' }
                sig_parts[#sig_parts + 1] = ('it:%d:%d:%d'):format(row, cs, ce)
                pos = close + 1
              else
                pos = s + 1
              end
            end
          end
        end
      end
    end
  end

  local sig = table.concat(sig_parts, ';')
  if not rewritten and sig == block.md_sig then
    return
  end
  drop_md(st, block)
  for _, op in ipairs(ops) do
    local ok_m, id
    if op.kind == 'conceal' then
      ok_m, id = pcall(vim.api.nvim_buf_set_extmark, st.buf, md_ns, op.row, op.cs, {
        end_row = op.row,
        end_col = op.ce,
        conceal = '',
        priority = 90,
      })
    elseif op.kind == 'hl' then
      ok_m, id = pcall(vim.api.nvim_buf_set_extmark, st.buf, md_ns, op.row, op.cs, {
        end_row = op.row,
        end_col = op.ce,
        hl_group = op.hl,
        priority = 90,
      })
    elseif op.kind == 'hr' then
      ok_m, id = pcall(vim.api.nvim_buf_set_extmark, st.buf, md_ns, op.row, 0, {
        end_row = op.row,
        end_col = op.len,
        conceal = '',
        virt_text = { { string.rep('─', 40), 'MhMdRule' } },
        virt_text_pos = 'inline',
        priority = 90,
      })
    elseif op.kind == 'fence_open' or op.kind == 'fence_close' or op.kind == 'fence_hide' then
      local opts = {
        end_row = op.row,
        end_col = op.len,
        conceal = '',
        priority = 90,
      }
      if op.kind == 'fence_close' then
        opts.virt_text = { { string.rep('─', 24), 'MhMdFence' } }
        opts.virt_text_pos = 'inline'
      end
      ok_m, id = pcall(vim.api.nvim_buf_set_extmark, st.buf, md_ns, op.row, 0, opts)
    end
    if ok_m and id then
      block.md_marks[#block.md_marks + 1] = id
    end
  end
  block.md_sig = sig
end

local function rescan_links(st, block, base_row, lines, rewritten)
  local has_candidate = false
  for _, line in ipairs(lines) do
    if line:lower():find('file://', 1, true) then
      has_candidate = true
      break
    end
  end
  if not has_candidate then
    if block.link_sig and block.link_sig ~= '' then
      drop_links(st, block)
    end
    return
  end
  local found = {}
  local link_map = {}
  local sig_parts = {}
  local fence
  for i, line in ipairs(lines) do
    if fence then
      if fence_closes(line, fence) then
        fence = nil
      end
    else
      local run = fence_open(line)
      if run then
        fence = run
      elseif line:lower():find('file://', 1, true) then
        local row = base_row + i - 1
        local links = file_link.parse_line(line)
        if #links > 0 then
          found[#found + 1] = { row = row, links = links }
          local spans = {}
          for _, lk in ipairs(links) do
            spans[#spans + 1] = { lk.col_start, lk.col_end }
            sig_parts[#sig_parts + 1] = ('%d:%d:%d:%s'):format(row, lk.col_start, lk.col_end, lk.uri or '')
          end
          link_map[row] = spans
        end
      end
    end
  end
  local sig = table.concat(sig_parts, ';')
  if rewritten or sig ~= block.link_sig then
    drop_links(st, block)
    for _, item in ipairs(found) do
      local ids = file_link.apply_line_marks(st.buf, item.row, item.links)
      vim.list_extend(block.link_marks, ids)
    end
    block.link_sig = sig
  end
  return link_map
end

-- Re-parse one message after its text changed. Returns true when folds may
-- need to be re-evaluated.
local function rescan(st, block, rewritten)
  st.fold_dirty = true
  local spos = mark_pos(st, block.start_mark)
  local epos = mark_pos(st, block.end_mark)
  if not spos or not epos or epos[1] < spos[1] then
    return false
  end
  local lines = vim.api.nvim_buf_get_lines(st.buf, spos[1], epos[1] + 1, false)
  if block.kind == 'tool' or block.kind == 'thought' then
    rescan_markdown(st, block, spos[1], lines, nil, rewritten)
    return false
  end
  if block.kind ~= 'assistant' and block.kind ~= 'user' and block.kind ~= 'system' and block.kind ~= 'error' then
    return false
  end
  local link_map = rescan_links(st, block, spos[1], lines, rewritten)
  rescan_markdown(st, block, spos[1], lines, link_map, rewritten)
  if block.kind ~= 'assistant' and block.kind ~= 'user' then
    return false
  end
  local had = #(block.regions or {}) > 0
  local regions, pills = parse_regions(lines, block.kind == 'assistant')
  block.regions = regions

  local sig = {}
  for _, pill in ipairs(pills) do
    sig[#sig + 1] = pill.row .. ':' .. pill.lang
  end
  sig = table.concat(sig, ',')
  if rewritten or sig ~= block.pill_sig then
    drop_pills(st, block)
    for _, pill in ipairs(pills) do
      local opts = { line_hl_group = 'MhCodeBlock' }
      if pill.lang ~= '' then
        opts.virt_text = { { ' ' .. pill.lang .. ' ', 'MhCodeLang' } }
        opts.virt_text_pos = 'eol'
      end
      block.pill_marks[#block.pill_marks + 1] =
        vim.api.nvim_buf_set_extmark(st.buf, code_ns, spos[1] + pill.row, 0, opts)
    end
    block.pill_sig = sig
  end
  return had or #regions > 0
end

--- Open code blocks (and `<details open>`) once per window; afterwards the
--- user's own za/<CR> state is left alone.
function M.open_default_folds(st, win)
  if not vim.api.nvim_win_is_valid(win) or vim.api.nvim_win_get_buf(win) ~= st.buf then
    return
  end
  local seen = st.opened[win] or {}
  st.opened[win] = seen
  local pending = {}
  for _, r in ipairs(M.fold_ranges(st.tab)) do
    if r.open and not seen[r.key] then
      pending[#pending + 1] = r
    end
  end
  if #pending == 0 then
    return
  end
  pcall(vim.api.nvim_win_call, win, function()
    for _, r in ipairs(pending) do
      local lnum = r.start + 1
      -- Folds are not updated during Insert mode; retried on InsertLeave.
      if vim.fn.foldlevel(lnum) > 0 then
        if vim.fn.foldclosed(lnum) ~= -1 then
          vim.cmd(lnum .. 'foldopen')
        end
        seen[r.key] = true
      end
    end
  end)
end

local range_at

-- Vim only re-evaluates foldexpr near edited lines, but a closing fence or
-- </details> (or merging consecutive tool blocks) changes earlier lines too.
local function refresh_folds(st, block)
  local spos = mark_pos(st, block.start_mark)
  local epos = mark_pos(st, block.end_mark)
  if not spos or not epos then
    return
  end
  local rstart, rend = spos[1], epos[1]
  if block.kind == 'tool' then
    local r = range_at(M.fold_ranges(st.tab), spos[1])
    if r then
      rstart = math.min(rstart, r.start)
      rend = math.max(rend, r['end'])
    end
  end
  for _, win in ipairs(vim.fn.win_findbuf(st.buf)) do
    if vim._foldupdate then
      pcall(vim._foldupdate, win, rstart, rend + 1)
    else
      pcall(function()
        vim.wo[win][0].foldmethod = 'expr'
      end)
    end
    M.open_default_folds(st, win)
  end
end

local function replace_block(st, block, text)
  local spos = mark_pos(st, block.start_mark)
  local epos = mark_pos(st, block.end_mark)
  if not spos or not epos then
    return false
  end
  local follow = bottom_windows(st)
  local lines = split_lines(text)
  write(st.buf, function()
    vim.api.nvim_buf_set_text(st.buf, spos[1], spos[2], epos[1], epos[2], lines)
  end)
  st.stats.set_text = st.stats.set_text + 1
  place_header(st.buf, spos[1], spos[2], block.header_line, block.header_mark)
  pcall(vim.api.nvim_buf_del_extmark, st.buf, ns, block.end_mark)
  local erow = spos[1] + #lines - 1
  local ecol = (#lines == 1) and (spos[2] + #lines[1]) or #lines[#lines]
  block.end_mark = vim.api.nvim_buf_set_extmark(st.buf, ns, erow, ecol, {
    right_gravity = not block.finished,
  })
  if rescan(st, block, true) or block.kind == 'tool' or block.kind == 'thought' then
    refresh_folds(st, block)
  end
  follow_windows(st, follow)
  return true
end

local HEADERS = {
  user = { label = 'You', hl = 'MhUser' },
  assistant = { label = 'Assistant', hl = 'MhAssistant' },
  system = { label = 'System', hl = 'MhDim' },
  tool = { label = 'Tool', hl = 'MhTool', compact = true },
  thought = { label = 'Thought', hl = 'MhDim', compact = true },
  error = { label = 'Error', hl = 'MhErr' },
}

local MCP_TOOL_PREFIXES = {
  'mcp__mini%-harness__',
  'mcp__mini_harness__',
  'mcp_mini%-harness_',
  'mcp_mini_harness_',
  'mini%-harness/',
  'mini_harness/',
  'mini%-harness:',
  'mini_harness:',
}

local function normalize_mcp_tool_title(raw)
  if type(raw) ~= 'string' and type(raw) ~= 'number' then
    return nil
  end
  local s = vim.trim(tostring(raw):gsub('%c', ' '))
  if s == '' then
    return nil
  end
  local after_mcp = s:match('^MCP Tool%s+(.+)$')
  if after_mcp then
    s = vim.trim(after_mcp)
  else
    local after_run = s:match('^[Rr]un%s+(.+)$')
    if after_run then
      local lower = after_run:lower()
      local is_mcp = lower:match('^mcp[%(_]') ~= nil
        or lower:match('^mini[_%-]harness[:/]') ~= nil
      if is_mcp then
        s = vim.trim(after_run)
      end
    end
  end
  local paren_tool = s:match('^mcp%(mini[_%-]harness/([^%)]+)%)$')
  if paren_tool then
    s = vim.trim(paren_tool)
  else
    local lower = s:lower()
    for _, pat in ipairs(MCP_TOOL_PREFIXES) do
      local _, e = lower:find('^' .. pat)
      if e then
        s = vim.trim(s:sub(e + 1))
        break
      end
    end
  end
  return s ~= '' and s or nil
end

-- Return the header's single virtual line as a list of {text, hl} chunks.
local function header_line(opts)
  local kind = opts.kind or 'assistant'
  local spec = HEADERS[kind] or { label = kind, hl = 'MhAssistant' }
  local parts = { spec.label }
  local function add(value)
    -- Bridge payloads may carry vim.NIL; only strings and numbers are shown.
    if type(value) == 'string' or type(value) == 'number' then
      local part = tostring(value):gsub('%c', ' ')
      if part ~= '' then
        parts[#parts + 1] = part
      end
    end
  end
  if kind == 'tool' then
    add(normalize_mcp_tool_title(opts.title))
  elseif kind == 'assistant' then
    add(opts.model)
  end
  add(opts.time or os.date('%H:%M'))
  local tok = opts.tokens or opts.tok
  if (type(tok) == 'string' and tok ~= '') or type(tok) == 'number' then
    add(tok .. ' tok')
  end
  local text = table.concat(parts, ' · ')
  text = spec.compact and ('▸ ' .. text) or ('━━ ' .. text .. ' ━━')
  return { { text, opts.hl or spec.hl } }
end

--- Strip C0 control bytes except \n and \t (ESC included).
function M.sanitize(text)
  if type(text) ~= 'string' then
    return ''
  end
  text = text:gsub('%z', '')
  return (text:gsub('[\1-\8\11-\31\127]', ''))
end

local function fence_info(text)
  local open, max_len = nil, 0
  for _, line in ipairs(split_lines(text)) do
    local ticks, rest = line:match('^%s*(`+)(.*)$')
    if ticks then
      local n = #ticks
      if n > max_len then
        max_len = n
      end
      if not open then
        open = { len = n }
      elseif n >= open.len and rest:match('^%s*$') then
        open = nil
      end
    end
  end
  return open, max_len
end

local function ensure_newline(text)
  if text:sub(-1) == '\n' then
    return ''
  end
  return '\n'
end

--- CommonMark fence healing. Tool/thought blocks are wrapped in N+1 backticks.
function M.heal(text, kind)
  text = M.sanitize(text)
  if text == '' then
    return ''
  end
  if kind == 'tool' or kind == 'thought' then
    local _, max_len = fence_info(text)
    local fence = string.rep('`', math.max(3, max_len + 1))
    return fence .. '\n' .. text .. ensure_newline(text) .. fence
  end
  local open = fence_info(text)
  if open then
    return text .. ensure_newline(text) .. string.rep('`', open.len)
  end
  return text
end

function M.setup(opts)
  opts = opts or {}
  config.workspace_root = opts.workspace_root or config.workspace_root
  config.on_focus_prompt = opts.on_focus_prompt or config.on_focus_prompt
  for _, st in pairs(states) do
    st.workspace_root = config.workspace_root
  end
  if opts.workspace_root ~= nil then
    file_link.setup({ workspace_root = config.workspace_root })
  end
end

--- Return (creating if needed) the chat buffer for a tabpage.
function M.get(tab)
  return get_state(tab, true).buf
end

function M.state(tab)
  return get_state(tab, true)
end

function M.stats(tab)
  return get_state(tab, true).stats
end

function M.begin_block(id, opts, tab)
  if id == nil then
    error('block id is required')
  end
  opts = opts or {}
  local st = get_state(tab, true)
  local buf = st.buf
  local follow = bottom_windows(st)
  if st.has_content then
    local last = vim.api.nvim_buf_line_count(buf) - 1
    local line = vim.api.nvim_buf_get_lines(buf, last, last + 1, false)[1] or ''
    -- Pin any trailing block end_mark on `last` so the separator newline does
    -- not drag a previous tool/thought fold boundary onto the new block's line.
    local pinned = {}
    for i = #st.order, 1, -1 do
      local prev = st.blocks[st.order[i]]
      if prev and prev.id ~= id then
        local epos = mark_pos(st, prev.end_mark)
        if epos and epos[1] == last and epos[2] == #line then
          pinned[#pinned + 1] = { block = prev, row = epos[1], col = epos[2] }
        elseif epos and epos[1] < last then
          break
        end
      end
    end
    write(buf, function()
      vim.api.nvim_buf_set_text(buf, last, #line, last, #line, { '', '' })
    end)
    for _, item in ipairs(pinned) do
      pcall(vim.api.nvim_buf_del_extmark, buf, ns, item.block.end_mark)
      item.block.end_mark = vim.api.nvim_buf_set_extmark(buf, ns, item.row, item.col, {
        right_gravity = not item.block.finished,
      })
    end
    st.stats.set_text = st.stats.set_text + 1
  end
  local row = vim.api.nvim_buf_line_count(buf) - 1
  local old = st.blocks[id]
  if old then
    pcall(vim.api.nvim_buf_del_extmark, buf, ns, old.start_mark)
    pcall(vim.api.nvim_buf_del_extmark, buf, ns, old.end_mark)
    pcall(vim.api.nvim_buf_del_extmark, buf, ns, old.header_mark)
    drop_pills(st, old)
    drop_links(st, old)
    drop_md(st, old)
    for i, value in ipairs(st.order) do
      if value == id then
        table.remove(st.order, i)
        break
      end
    end
  end
  local start_mark = vim.api.nvim_buf_set_extmark(buf, ns, row, 0, { right_gravity = false })
  local end_mark = vim.api.nvim_buf_set_extmark(buf, ns, row, 0, { right_gravity = true })
  local kind = opts.kind or 'assistant'
  local virt_line = header_line(opts)
  local header_mark = place_header(buf, row, 0, virt_line)
  local block = {
    id = id,
    kind = kind,
    title = normalize_mcp_tool_title(opts.title),
    prefenced = opts.prefenced == true,
    header_opts = {
      kind = kind,
      model = opts.model,
      time = opts.time or os.date('%H:%M'),
      tokens = opts.tokens or opts.tok,
      hl = opts.hl,
    },
    start_mark = start_mark,
    end_mark = end_mark,
    header_mark = header_mark,
    header_line = virt_line,
    finished = false,
    regions = {},
    pill_marks = {},
    pill_sig = '',
    link_marks = {},
    link_sig = '',
    md_marks = {},
    md_sig = '',
  }
  st.blocks[id] = block
  st.order[#st.order + 1] = id
  st.has_content = true
  st.fold_dirty = true
  if kind == 'tool' or kind == 'thought' then
    refresh_folds(st, block)
  end
  follow_windows(st, follow)
  return buf
end

--- O(1) streaming append at the block end extmark.
function M.append(id, text, tab)
  local st = get_state(tab, false)
  if not st then
    return false
  end
  local block = st.blocks[id]
  if not block then
    return false
  end
  text = M.sanitize(text)
  if text == '' then
    return true
  end
  local pos = mark_pos(st, block.end_mark)
  if not pos then
    return false
  end
  local follow = bottom_windows(st)
  local lines = split_lines(text)
  write(st.buf, function()
    vim.api.nvim_buf_set_text(st.buf, pos[1], pos[2], pos[1], pos[2], lines)
  end)
  st.stats.set_text = st.stats.set_text + 1
  st.stats.appends = st.stats.appends + 1
  if rescan(st, block) or ((block.kind == 'tool' or block.kind == 'thought') and #lines > 1) then
    refresh_folds(st, block)
  end
  follow_windows(st, follow)
  return true
end

function M.set_title(id, title, tab)
  local st = get_state(tab, false)
  if not st then
    return false
  end
  local block = st.blocks[id]
  if not block then
    return false
  end
  local norm = normalize_mcp_tool_title(title)
  if not norm or norm == block.title then
    return false
  end
  block.title = norm
  local opts = vim.tbl_extend('force', block.header_opts or { kind = block.kind }, { title = norm })
  block.header_line = header_line(opts)
  local spos = mark_pos(st, block.start_mark)
  if spos then
    place_header(st.buf, spos[1], spos[2], block.header_line, block.header_mark)
  end
  st.fold_dirty = true
  if block.kind == 'tool' or block.kind == 'thought' then
    refresh_folds(st, block)
  end
  return true
end

function M.set_text(id, text, tab)
  local st = get_state(tab, true)
  local block = st.blocks[id]
  if not block then
    return false
  end
  local heal_kind = (block.kind == 'tool' and block.prefenced) and 'assistant' or block.kind
  local healed = M.heal(text, heal_kind)
  return replace_block(st, block, healed)
end

--- Finalize a block, healing an unbalanced fence (and wrapping tool/thought).
function M.finish(id, tab)
  local st = get_state(tab, false)
  if not st then
    return nil
  end
  local block = st.blocks[id]
  if not block or block.finished then
    return block and M.block_text(id, tab) or nil
  end
  local follow = bottom_windows(st)
  block.finished = true
  local raw = M.block_text(id, tab)
  local heal_kind = (block.kind == 'tool' and block.prefenced) and 'assistant' or block.kind
  local healed = M.heal(raw, heal_kind)
  if healed ~= raw then
    replace_block(st, block, healed)
  else
    local epos = mark_pos(st, block.end_mark)
    if epos then
      pcall(vim.api.nvim_buf_del_extmark, st.buf, ns, block.end_mark)
      block.end_mark = vim.api.nvim_buf_set_extmark(st.buf, ns, epos[1], epos[2], { right_gravity = false })
    end
  end
  st.fold_dirty = true
  if healed == raw and (rescan(st, block) or block.kind == 'tool' or block.kind == 'thought') then
    refresh_folds(st, block)
  end
  follow_windows(st, follow)
  return healed
end

function M.block_text(id, tab)
  local st = get_state(tab, true)
  local block = st.blocks[id]
  if not block then
    return ''
  end
  local spos = mark_pos(st, block.start_mark)
  local epos = mark_pos(st, block.end_mark)
  if not spos or not epos or epos[1] < spos[1] then
    return ''
  end
  local lines = vim.api.nvim_buf_get_lines(st.buf, spos[1], epos[1] + 1, false)
  if #lines == 0 then
    return ''
  end
  lines[1] = lines[1]:sub(spos[2] + 1)
  if epos[2] < #lines[#lines] then
    lines[#lines] = lines[#lines]:sub(1, epos[2])
  end
  return table.concat(lines, '\n')
end

function M.clear(tab)
  local st = get_state(tab, true)
  vim.api.nvim_buf_clear_namespace(st.buf, ns, 0, -1)
  vim.api.nvim_buf_clear_namespace(st.buf, code_ns, 0, -1)
  vim.api.nvim_buf_clear_namespace(st.buf, md_ns, 0, -1)
  vim.api.nvim_buf_clear_namespace(st.buf, file_link.namespace(), 0, -1)
  write(st.buf, function()
    vim.api.nvim_buf_set_lines(st.buf, 0, -1, false, { '' })
  end)
  st.blocks, st.order, st.opened = {}, {}, {}
  st.fold_cache = {}
  st.fold_dirty = true
  st.has_content = false
  st.stats.set_lines = st.stats.set_lines + 1
end

local TOOL_GROUP_MIN = 3

local function tool_label(block)
  local norm = normalize_mcp_tool_title(block.title)
  if not norm then
    return nil
  end
  return norm:match('^([%w_%.%-/]+)') or norm:match('^(%S+)')
end

local function tool_display_title(block)
  local norm = normalize_mcp_tool_title(block.title)
  if not norm then
    return nil
  end
  if #norm > 60 then
    return norm:sub(1, 59) .. '…'
  end
  return norm
end

local function summarize_tool_group(blocks, first_idx, last_idx)
  local counts, names = {}, {}
  for k = first_idx, last_idx do
    local name = tool_label(blocks[k])
    if name then
      if not counts[name] then
        names[#names + 1] = name
        counts[name] = 0
      end
      counts[name] = counts[name] + 1
    end
  end
  if #names == 0 then
    return nil
  end
  local parts = {}
  local limit = math.min(#names, 4)
  for idx = 1, limit do
    local name = names[idx]
    local n = counts[name]
    parts[#parts + 1] = n > 1 and (name .. '×' .. n) or name
  end
  if #names > limit then
    parts[#parts + 1] = ('+%d'):format(#names - limit)
  end
  return table.concat(parts, ', ')
end

local function block_end_row(st, blocks, starts, i)
  local epos = mark_pos(st, blocks[i].end_mark)
  local last = epos and epos[1] or -1
  if starts[i + 1] and last >= starts[i + 1] then
    last = starts[i + 1] - 1
  end
  return last
end

--- Sorted, non-overlapping 0-based fold spans: whole tool/thought blocks
--- (collapsing 3+ consecutive tool blocks into a single group), plus
--- <details> and fenced code inside messages (cached per block by rescan).
function M.fold_ranges(tab)
  local st = get_state(tab, true)
  if not st.fold_dirty then
    return st.fold_cache
  end
  local blocks, starts = {}, {}
  for _, id in ipairs(st.order) do
    local block = st.blocks[id]
    local spos = block and mark_pos(st, block.start_mark)
    if spos then
      blocks[#blocks + 1] = block
      starts[#blocks] = spos[1]
    end
  end
  local ranges = {}
  -- `st.order` is buffer order and regions are parsed top-down: already sorted.
  local i = 1
  while i <= #blocks do
    local block = blocks[i]
    local first = starts[i]
    if block.kind == 'tool' then
      local j = i + 1
      while j <= #blocks and blocks[j].kind == 'tool' do
        j = j + 1
      end
      local run = j - i
      if run >= TOOL_GROUP_MIN then
        local group_end = -1
        local children = {}
        for k = i, j - 1 do
          local kf = starts[k]
          local kl = block_end_row(st, blocks, starts, k)
          if kl >= kf then
            group_end = math.max(group_end, kl)
            children[#children + 1] = {
              start = kf,
              ['end'] = kl,
              id = blocks[k].id,
              kind = 'tool',
              title = tool_display_title(blocks[k]),
            }
          end
        end
        if group_end >= first then
          ranges[#ranges + 1] = {
            start = first,
            ['end'] = group_end,
            kind = 'tool_group',
            count = run,
            summary = summarize_tool_group(blocks, i, j - 1),
            children = children,
          }
        end
      else
        for k = i, j - 1 do
          local kf = starts[k]
          local kl = block_end_row(st, blocks, starts, k)
          if kl >= kf then
            ranges[#ranges + 1] = {
              start = kf,
              ['end'] = kl,
              id = blocks[k].id,
              kind = 'tool',
              title = tool_display_title(blocks[k]),
            }
          end
        end
      end
      i = j
    elseif block.kind == 'thought' then
      local last = block_end_row(st, blocks, starts, i)
      if last >= first then
        ranges[#ranges + 1] = { start = first, ['end'] = last, id = block.id, kind = 'thought' }
      end
      i = i + 1
    elseif #block.regions > 0 then
      local last = block_end_row(st, blocks, starts, i)
      for _, r in ipairs(block.regions) do
        if first + r['end'] <= last then
          ranges[#ranges + 1] = {
            start = first + r.start,
            ['end'] = first + r['end'],
            id = block.id,
            kind = r.kind,
            label = r.label,
            open = r.open,
            key = tostring(block) .. ':' .. r.start,
          }
        end
      end
      i = i + 1
    else
      i = i + 1
    end
  end
  st.fold_cache = ranges
  st.fold_dirty = false
  return ranges
end

range_at = function(ranges, row)
  local lo, hi, found = 1, #ranges, nil
  while lo <= hi do
    local mid = math.floor((lo + hi) / 2)
    local r = ranges[mid]
    if r.start <= row then
      found = r
      lo = mid + 1
    else
      hi = mid - 1
    end
  end
  if found and row <= found['end'] then
    return found
  end
end

function M.foldexpr(lnum)
  local st = state_by_buf(vim.api.nvim_get_current_buf()) or current_state()
  if not st then
    return '0'
  end
  local row = lnum - 1
  local found = range_at(M.fold_ranges(st.tab), row)
  if not found then
    return '0'
  end
  if found.kind == 'tool_group' and found.children then
    local child = range_at(found.children, row)
    if child then
      if row == child.start then
        return '>2'
      end
      return '2'
    end
  end
  if row == found.start then
    return '>1'
  end
  return '1'
end

local function format_tool_fold(title, count)
  local lines_label = count == 1 and 'line' or 'lines'
  if title and title ~= '' then
    return ('▸ tool · %s (%d %s)'):format(title, count, lines_label)
  end
  return ('▸ tool (%d %s)'):format(count, lines_label)
end

function M.foldtext(lnum, level)
  lnum = lnum or vim.v.foldstart
  level = level or vim.v.foldlevel
  local st = state_by_buf(vim.api.nvim_get_current_buf()) or current_state()
  local r = st and range_at(M.fold_ranges(st.tab), lnum - 1)
  if not r then
    return vim.fn.getline(lnum)
  end
  if r.kind == 'tool_group' then
    if type(level) == 'number' and level >= 2 and r.children then
      local child = range_at(r.children, lnum - 1)
      if child then
        local ccount = child['end'] - child.start + 1
        return format_tool_fold(child.title, ccount)
      end
    end
    local count = r['end'] - r.start + 1
    if r.summary and r.summary ~= '' then
      return ('▸ %d tool calls (%s)'):format(r.count, r.summary)
    end
    return ('▸ %d tool calls (%d %s)'):format(r.count, count, count == 1 and 'line' or 'lines')
  end
  local count = r['end'] - r.start + 1
  if r.kind == 'tool' then
    return format_tool_fold(r.title, count)
  end
  local label = r.kind
  if r.kind == 'details' then
    label = r.label
  elseif r.kind == 'code' then
    label = 'code [' .. (r.label ~= '' and r.label or 'text') .. ']'
  end
  return ('▸ %s (%d %s)'):format(label, count, count == 1 and 'line' or 'lines')
end

function M.fold_at_cursor(st)
  st = st or current_state()
  if not st then
    return false
  end
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  return range_at(M.fold_ranges(st.tab), row) ~= nil
end

--- Open a markdown `file://` link under cursor or a workspace-confined file path
--- (supports file:line[:col]).
function M.gf(path, st)
  st = st or current_state()
  local ws = (st and st.workspace_root) or config.workspace_root
  if not path or path == '' then
    local buf = st and st.buf or vim.api.nvim_get_current_buf()
    local link = file_link.link_at_cursor(buf, 0)
    if link then
      return file_link.open(link, { workspace_root = ws })
    end
    path = vim.fn.expand('<cfile>')
  elseif type(path) == 'string' and path:lower():match('^file://') then
    return file_link.open_uri(path, { workspace_root = ws })
  end
  if not path or path == '' then
    return false
  end
  local file, line, col = path:match('^(.-):(%d+):(%d+)$')
  if not file then
    file, line = path:match('^(.-):(%d+)$')
  end
  if not file then
    file = path
  end
  local denied, reason, real = file_link.is_denied(file)
  if denied then
    notify('refusing to open restricted path (' .. safe.str(reason) .. '): ' .. file, vim.log.levels.ERROR)
    return false
  end
  local root = (st and st.workspace_root) or config.workspace_root
  if root and root ~= '' then
    local rroot = uv().fs_realpath(root) or vim.fn.fnamemodify(root, ':p')
    rroot = rroot:gsub('/+$', '')
    if real ~= rroot and real:sub(1, #rroot + 1) ~= rroot .. '/' then
      notify('refusing to open a file outside the workspace: ' .. file, vim.log.levels.ERROR)
      return false
    end
  end
  local stat = uv().fs_stat(real)
  if not stat or stat.type ~= 'file' then
    notify('not a regular file: ' .. file, vim.log.levels.ERROR)
    return false
  end
  if stat.size and stat.size > MAX_FILE then
    notify('file is too large to open: ' .. file, vim.log.levels.ERROR)
    return false
  end
  vim.cmd.edit({ args = { real } })
  if line then
    pcall(vim.api.nvim_win_set_cursor, 0, { tonumber(line), math.max(0, (tonumber(col) or 1) - 1) })
  end
  return true
end

function M.refresh_links(tab)
  local st = get_state(tab, false)
  if st and safe.buf_ok(st.buf) then
    file_link.decorate_buffer(st.buf)
  end
end

function M.scroll_to_bottom(tab)
  local st = get_state(tab, true)
  follow_windows(st, vim.fn.win_findbuf(st.buf))
end

--- Show or clear a dimmed virtual-text activity indicator at the bottom of mh_chat.
function M.set_activity(tab, text)
  local empty = text == nil or text == ''
  local st = get_state(tab, false)
  if not st then
    if empty then
      return
    end
    if tab ~= nil and not vim.api.nvim_tabpage_is_valid(tab) then
      return
    end
    st = get_state(tab, true)
  end
  if not st or not vim.api.nvim_buf_is_valid(st.buf) then
    return
  end
  vim.api.nvim_buf_clear_namespace(st.buf, activity_ns, 0, -1)
  if empty then
    st.activity_mark = nil
    return
  end
  local row = math.max(0, vim.api.nvim_buf_line_count(st.buf) - 1)
  st.activity_mark = vim.api.nvim_buf_set_extmark(st.buf, activity_ns, row, 0, {
    virt_lines = { { { tostring(text), 'MhDim' } } },
    virt_lines_above = false,
  })
end

function M.show(tab)
  local st = get_state(tab, true)
  vim.api.nvim_win_set_buf(0, st.buf)
  return st.buf
end

function M.close(tab)
  tab = tab or vim.api.nvim_get_current_tabpage()
  local st = states[tab]
  if not st then
    return
  end
  states[tab] = nil
  if st.buf and vim.api.nvim_buf_is_valid(st.buf) then
    pcall(vim.api.nvim_buf_delete, st.buf, { force = true })
  end
end

_G.MhChatFold = M.foldexpr
_G.MhChatFoldText = function()
  return M.foldtext()
end

vim.api.nvim_create_autocmd('InsertLeave', {
  group = vim.api.nvim_create_augroup('mh_chat_folds', { clear = true }),
  callback = function()
    vim.schedule(function()
      for _, st in pairs(states) do
        if st.buf and vim.api.nvim_buf_is_valid(st.buf) then
          for _, id in ipairs(st.order) do
            local block = st.blocks[id]
            if block and #block.regions > 0 then
              refresh_folds(st, block)
            end
          end
        end
      end
    end)
  end,
  desc = 'mini-harness chat folds deferred by Insert mode',
})

return M
