-- Markdown `file://` link parsing, chat rendering, readonly tabpage viewer, and
-- explicit confirmation-gated edit transition for the mini-harness Neovim UI.
local M = {}

local api = vim.api
local plugin_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(plugin_dir .. '/safe.lua')
package.loaded['mh.safe'] = safe

local link_ns = api.nvim_create_namespace('mh_chat_file_links')
local target_ns = api.nvim_create_namespace('mh_file_link_target')

local DEFAULT_HIGHLIGHT_MS = 2500
local MAX_FILE = 50 * 1024 * 1024

local config = {
  workspace_root = nil,
  confirm = nil,
  highlight_ms = DEFAULT_HIGHLIGHT_MS,
}

-- Per-buffer state keyed by buffer handle.
local opened_buffers = {}
local commands_registered = false

local DENIED_SEGMENTS = {
  ['.ssh'] = true,
  ['.gnupg'] = true,
  ['.aws'] = true,
}

local DENIED_FILES = {
  ['.credentials.json'] = true,
  ['admin.token'] = true,
  ['ctl.token'] = true,
  ['serve.toml'] = true,
  ['secrets.json'] = true,
  ['.env'] = true,
}

local function uv()
  return vim.uv or vim.loop
end

local function notify(msg, level)
  safe.call(vim.notify, 'mini-harness: ' .. safe.str(msg), level or vim.log.levels.WARN)
end

function M.namespace()
  return link_ns
end

function M.target_namespace()
  return target_ns
end

function M.ensure_highlights()
  pcall(api.nvim_set_hl, 0, 'MhFileLink', { link = 'Underlined', default = true })
  pcall(api.nvim_set_hl, 0, 'MhFileLinkTarget', { link = 'Visual', default = true })
end

function M.setup(opts)
  opts = safe.tbl(opts)
  if opts.workspace_root ~= nil then
    config.workspace_root = opts.workspace_root ~= '' and opts.workspace_root or nil
  end
  if opts.confirm ~= nil then
    config.confirm = opts.confirm
  end
  if opts.highlight_ms ~= nil then
    config.highlight_ms = math.max(0, safe.num(opts.highlight_ms, DEFAULT_HIGHLIGHT_MS))
  end
end

--- Percent-decode `%XX` sequences in a URI path without altering `+`.
function M.url_decode(str)
  str = safe.str(str)
  return (str:gsub('%%(%x%x)', function(hex)
    return string.char(tonumber(hex, 16))
  end))
end

local function normalize_path(path)
  path = safe.str(path)
  if path == '' then
    return ''
  end
  local is_abs = path:sub(1, 1) == '/'
  local parts = {}
  for seg in path:gmatch('[^/]+') do
    if seg == '..' then
      if #parts > 0 and parts[#parts] ~= '..' then
        parts[#parts] = nil
      elseif not is_abs then
        parts[#parts + 1] = '..'
      end
    elseif seg ~= '.' and seg ~= '' then
      parts[#parts + 1] = seg
    end
  end
  local joined = table.concat(parts, '/')
  if is_abs then
    return '/' .. joined
  end
  return joined
end

--- Resolve symlinks via `uv.fs_realpath`, walking up ancestors if the leaf does
--- not exist yet (so symlinked parents like `/tmp/link/.ssh/x` still match).
function M.canonicalize(path)
  path = safe.str(path)
  if path == '' then
    return ''
  end
  local abs = normalize_path(vim.fn.fnamemodify(path, ':p'))
  local real = uv().fs_realpath(abs)
  if real then
    return normalize_path(real)
  end
  local tail = {}
  local cur = abs
  while cur ~= '' and cur ~= '/' do
    local parent = vim.fs.dirname(cur)
    local base = vim.fs.basename(cur)
    if base ~= '' and base ~= '.' then
      table.insert(tail, 1, base)
    end
    if parent == cur then
      break
    end
    local preal = uv().fs_realpath(parent)
    if preal then
      local out = normalize_path(preal)
      for _, seg in ipairs(tail) do
        out = (out == '/' and '' or out) .. '/' .. seg
      end
      return normalize_path(out)
    end
    cur = parent
  end
  return abs
end

local function is_within(path, dir)
  if path == '' or dir == '' then
    return false
  end
  dir = dir == '/' and '/' or dir:gsub('/+$', '')
  if dir == '/' then
    return path:sub(1, 1) == '/'
  end
  return path == dir or path:sub(1, #dir + 1) == dir .. '/'
end

local function denied_account_dirs()
  local dirs = {}
  local function add(p)
    if type(p) == 'string' and p ~= '' then
      dirs[#dirs + 1] = normalize_path(p)
      local canon = M.canonicalize(p)
      if canon ~= '' then
        dirs[#dirs + 1] = canon
      end
    end
  end
  add(vim.env.MINI_HARNESS_ACCOUNTS_DIR)
  if type(vim.env.MINI_HARNESS_STATE_DIR) == 'string' and vim.env.MINI_HARNESS_STATE_DIR ~= '' then
    add(vim.env.MINI_HARNESS_STATE_DIR .. '/accounts')
  end
  if type(vim.env.XDG_DATA_HOME) == 'string' and vim.env.XDG_DATA_HOME:sub(1, 1) == '/' then
    add(vim.env.XDG_DATA_HOME .. '/mini_harness/accounts')
  end
  if type(vim.env.XDG_STATE_HOME) == 'string' and vim.env.XDG_STATE_HOME:sub(1, 1) == '/' then
    add(vim.env.XDG_STATE_HOME .. '/mini_harness/accounts')
  end
  if type(vim.env.HOME) == 'string' and vim.env.HOME ~= '' then
    add(vim.env.HOME .. '/.local/share/mini_harness/accounts')
  end
  return dirs
end

local function check_single_path(p, account_dirs)
  if p == '' then
    return false
  end
  for _, dir in ipairs(account_dirs) do
    if is_within(p, dir) then
      return true, 'accounts directory'
    end
  end
  local suffix = '/mini_harness/accounts'
  if p == suffix or p:sub(-#suffix) == suffix or p:find(suffix .. '/', 1, true) then
    return true, 'mini_harness accounts directory'
  end
  for seg in p:gmatch('[^/]+') do
    if DENIED_SEGMENTS[seg] then
      return true, 'sensitive directory ' .. seg
    end
  end
  local base = vim.fs.basename(p)
  if DENIED_FILES[base] then
    return true, 'sensitive file ' .. base
  end
  return false
end

--- Resolve symlinks and check whether `path` falls into `<data>/accounts` or a
--- sensitive credential path/file. Returns `denied, reason, canonical_path`.
function M.is_denied(path)
  path = safe.str(path)
  if path == '' or path:find('%z', 1, true) then
    return true, 'invalid path', ''
  end
  local abs = normalize_path(vim.fn.fnamemodify(path, ':p'))
  local canon = M.canonicalize(path)
  local account_dirs = denied_account_dirs()

  local candidates = { abs, canon }
  local lstat = uv().fs_lstat(abs)
  if lstat and lstat.type == 'link' then
    local target = uv().fs_readlink(abs)
    if type(target) == 'string' and target ~= '' then
      if target:sub(1, 1) ~= '/' then
        target = vim.fs.dirname(abs) .. '/' .. target
      end
      candidates[#candidates + 1] = normalize_path(target)
      candidates[#candidates + 1] = M.canonicalize(target)
    end
  end

  for _, cand in ipairs(candidates) do
    local denied, reason = check_single_path(cand, account_dirs)
    if denied then
      return true, reason, canon
    end
  end
  return false, nil, canon
end

local function is_outside_workspace(real_path, workspace_root)
  local root = workspace_root
  if type(root) ~= 'string' or root == '' then
    root = vim.fn.getcwd()
  end
  local real_root = M.canonicalize(root)
  if real_root == '' then
    return true, safe.str(root)
  end
  return not is_within(real_path, real_root), real_root
end

--- Parse a `file://` URI (with optional `#L<n>` or `#L<n>-L<m>` fragment).
--- Returns `table` on success, or `nil, err_message` on non-file / malformed URIs.
function M.parse_uri(uri)
  if type(uri) ~= 'string' or uri == '' then
    return nil, 'empty URI'
  end
  local trimmed = vim.trim(uri)
  if not trimmed:lower():match('^file://') then
    return nil, 'not a file:// URI'
  end

  local base, frag = trimmed:match('^([^#]*)#(.*)$')
  if not base then
    base, frag = trimmed, nil
  end

  local after_scheme = base:sub(8) -- strip `file://`
  local raw_path
  if after_scheme:sub(1, 1) == '/' then
    raw_path = after_scheme
  elseif after_scheme:lower():match('^localhost/') then
    raw_path = after_scheme:sub(10)
  else
    return nil, 'unsupported or empty file:// URI'
  end

  local decoded = M.url_decode(raw_path)
  if decoded == '' or decoded:sub(1, 1) ~= '/' or decoded:find('%z', 1, true) then
    return nil, 'invalid file:// path'
  end

  local line, end_line, col, line_error
  if frag ~= nil and frag ~= '' then
    local s, e = frag:match('^[Ll](%d+)%-[Ll]?(%d+)$')
    if s and e then
      local ln, en = tonumber(s), tonumber(e)
      if not ln or not en or ln < 1 or en < 1 or en < ln then
        line_error = ('invalid line range #%s'):format(frag)
      else
        line, end_line = ln, en
      end
    else
      local s1, c1 = frag:match('^[Ll](%d+)[Cc](%d+)$')
      if not s1 then
        s1 = frag:match('^[Ll](%d+)$')
      end
      if s1 then
        local ln = tonumber(s1)
        if not ln or ln < 1 then
          line_error = ('invalid line number #%s'):format(frag)
        else
          line = ln
          if c1 then
            local cn = tonumber(c1)
            if cn and cn >= 1 then
              col = cn
            end
          end
        end
      else
        line_error = ('invalid line specifier #%s'):format(frag)
      end
    end
  end

  return {
    uri = trimmed,
    path = decoded,
    line = line,
    end_line = end_line,
    col = col,
    line_error = line_error,
  }
end

--- Parse all markdown `[label](file://...)` links on a single line.
--- Byte column spans (`col_start`, `col_rbracket`, `col_uri_start`, `col_end`)
--- are 0-based so they align with `nvim_buf_set_extmark` and `nvim_win_get_cursor`.
function M.parse_line(line)
  local links = {}
  if type(line) ~= 'string' or not line:find('[', 1, true) or not line:lower():find('file://', 1, true) then
    return links
  end
  local n = #line
  local i = 1
  while i <= n do
    local open_b = line:find('[', i, true)
    if not open_b then
      break
    end
    local backslashes = 0
    local k = open_b - 1
    while k >= 1 and line:sub(k, k) == '\\' do
      backslashes = backslashes + 1
      k = k - 1
    end
    if backslashes % 2 == 1 then
      i = open_b + 1
    else
      local depth = 1
      local j = open_b + 1
      local close_b = nil
      while j <= n do
        local ch = line:sub(j, j)
        if ch == '\\' then
          j = j + 2
        elseif ch == '[' then
          depth = depth + 1
          j = j + 1
        elseif ch == ']' then
          depth = depth - 1
          if depth == 0 then
            close_b = j
            break
          end
          j = j + 1
        else
          j = j + 1
        end
      end

      if not close_b or line:sub(close_b + 1, close_b + 1) ~= '(' then
        i = open_b + 1
      else
        local open_p = close_b + 1
        local pdepth = 1
        local p = open_p + 1
        local close_p = nil
        while p <= n do
          local ch = line:sub(p, p)
          if ch == '\\' then
            p = p + 2
          elseif ch == '(' then
            pdepth = pdepth + 1
            p = p + 1
          elseif ch == ')' then
            pdepth = pdepth - 1
            if pdepth == 0 then
              close_p = p
              break
            end
            p = p + 1
          else
            p = p + 1
          end
        end

        if not close_p then
          i = open_b + 1
        else
          local raw_target = vim.trim(line:sub(open_p + 1, close_p - 1))
          if raw_target:sub(1, 1) == '<' and raw_target:sub(-1) == '>' then
            raw_target = vim.trim(raw_target:sub(2, -2))
          end
          local uri_no_title = raw_target:match('^(%S+)%s+["\'].*["\']$')
          if uri_no_title then
            raw_target = uri_no_title
          end
          local parsed = M.parse_uri(raw_target)
          if parsed then
            parsed.label = line:sub(open_b + 1, close_b - 1)
            parsed.col_start = open_b - 1
            parsed.col_rbracket = close_b - 1
            parsed.col_uri_start = open_p - 1
            parsed.col_end = close_p
            links[#links + 1] = parsed
          end
          i = close_p + 1
        end
      end
    end
  end
  return links
end

--- Return the parsed `file://` link at 0-based byte column `col` on `line`, or nil.
function M.link_at(line, col)
  if type(line) ~= 'string' then
    return nil
  end
  col = safe.num(col, 0)
  for _, link in ipairs(M.parse_line(line)) do
    if col >= link.col_start and col < link.col_end then
      return link
    end
  end
  return nil
end

--- Return the parsed `file://` link under the cursor in `win`/`buf`, or nil.
function M.link_at_cursor(buf, win)
  win = win or 0
  if win ~= 0 and not safe.win_ok(win) then
    return nil
  end
  local ok_cur, cur = pcall(api.nvim_win_get_cursor, win)
  if not ok_cur or type(cur) ~= 'table' then
    return nil
  end
  buf = buf or api.nvim_win_get_buf(win)
  if not safe.buf_ok(buf) then
    return nil
  end
  local line = api.nvim_buf_get_lines(buf, cur[1] - 1, cur[1], false)[1]
  if not line then
    return nil
  end
  local link = M.link_at(line, cur[2])
  if link then
    link.row = cur[1] - 1
  end
  return link
end

local function line_suffix(link)
  if not link.line then
    return nil
  end
  local s = link.end_line and ('L%d-L%d'):format(link.line, link.end_line) or ('L%d'):format(link.line)
  local num_s = link.end_line and ('%d-%d'):format(link.line, link.end_line) or tostring(link.line)
  local lbl = safe.str(link.label)
  if lbl:find(s, 1, true) or lbl:find(':' .. num_s, 1, true) or lbl:find('#' .. num_s, 1, true) then
    return nil
  end
  return ':' .. s
end

--- Apply highlight, conceal, and inline line suffix extmarks for `links` on
--- 0-based `row` in `buf`. Returns the list of created extmark IDs.
function M.apply_line_marks(buf, row, links)
  if not safe.buf_ok(buf) or type(links) ~= 'table' or #links == 0 then
    return {}
  end
  M.ensure_highlights()
  local ids = {}
  local has_inline = vim.fn.has('nvim-0.10') == 1
  for _, link in ipairs(links) do
    local ok1, id1 = pcall(api.nvim_buf_set_extmark, buf, link_ns, row, link.col_start, {
      end_col = link.col_uri_start,
      hl_group = 'MhFileLink',
      priority = 200,
    })
    if ok1 and id1 then
      ids[#ids + 1] = id1
    end
    local ok2, id2 = pcall(api.nvim_buf_set_extmark, buf, link_ns, row, link.col_uri_start, {
      end_col = link.col_end,
      conceal = '',
      priority = 200,
    })
    if ok2 and id2 then
      ids[#ids + 1] = id2
    end
    local suffix = line_suffix(link)
    if suffix and has_inline then
      local ok3, id3 = pcall(api.nvim_buf_set_extmark, buf, link_ns, row, link.col_rbracket, {
        virt_text = { { suffix, 'MhFileLink' } },
        virt_text_pos = 'inline',
        priority = 200,
      })
      if ok3 and id3 then
        ids[#ids + 1] = id3
      end
    end
  end
  return ids
end

--- Re-render link extmarks across an entire buffer (e.g. raw `lines` updates).
function M.decorate_buffer(buf)
  if not safe.buf_ok(buf) then
    return {}
  end
  pcall(api.nvim_buf_clear_namespace, buf, link_ns, 0, -1)
  local ids = {}
  local lines = api.nvim_buf_get_lines(buf, 0, -1, false)
  for idx, line in ipairs(lines) do
    local links = M.parse_line(line)
    if #links > 0 then
      vim.list_extend(ids, M.apply_line_marks(buf, idx - 1, links))
    end
  end
  return ids
end

local function clear_target_highlight(buf)
  local st = opened_buffers[buf]
  if st then
    if st.timer then
      pcall(st.timer.stop, st.timer)
      pcall(st.timer.close, st.timer)
      st.timer = nil
    end
    if st.hl_group_id then
      pcall(api.nvim_del_augroup_by_id, st.hl_group_id)
      st.hl_group_id = nil
    end
  end
  if safe.buf_ok(buf) then
    pcall(api.nvim_buf_clear_namespace, buf, target_ns, 0, -1)
  end
end

local function highlight_target_range(buf, start_line, end_line, duration_ms)
  M.ensure_highlights()
  clear_target_highlight(buf)
  if not safe.buf_ok(buf) then
    return
  end
  for lnum = start_line, end_line do
    pcall(api.nvim_buf_set_extmark, buf, target_ns, lnum - 1, 0, {
      line_hl_group = 'MhFileLinkTarget',
      priority = 210,
    })
  end
  local st = opened_buffers[buf]
  if not st then
    return
  end
  local grp = safe.augroup('mh_file_link_target_' .. buf)
  st.hl_group_id = grp
  local target_row = start_line
  api.nvim_create_autocmd('CursorMoved', {
    group = grp,
    buffer = buf,
    callback = safe.wrap(function()
      local win = api.nvim_get_current_win()
      if safe.win_ok(win) and api.nvim_win_get_buf(win) == buf then
        local ok_c, cur = pcall(api.nvim_win_get_cursor, win)
        if ok_c and cur[1] == target_row and cur[2] == 0 then
          return false
        end
      end
      clear_target_highlight(buf)
      return true
    end, 'file_link CursorMoved'),
  })
  duration_ms = safe.num(duration_ms, DEFAULT_HIGHLIGHT_MS)
  if duration_ms > 0 then
    local timer = uv().new_timer()
    if timer then
      st.timer = timer
      timer:start(duration_ms, 0, vim.schedule_wrap(safe.wrap(function()
        if st.timer ~= timer then
          return
        end
        clear_target_highlight(buf)
      end, 'file_link highlight timer')))
    end
  end
end

local function close_readonly_view(buf)
  local st = opened_buffers[buf]
  clear_target_highlight(buf)
  local tab = api.nvim_get_current_tabpage()
  local meta = vim.t[tab].mh_file_link
  local origin_tab = st and st.origin_tab
  local origin_win = st and st.origin_win
  if #api.nvim_list_tabpages() > 1 and type(meta) == 'table' and meta.buf == buf then
    pcall(vim.cmd, 'tabclose')
    if origin_tab and api.nvim_tabpage_is_valid(origin_tab) then
      pcall(api.nvim_set_current_tabpage, origin_tab)
      if origin_win and api.nvim_win_is_valid(origin_win) then
        local ok_t, wtab = pcall(api.nvim_win_get_tabpage, origin_win)
        if ok_t and wtab == origin_tab then
          pcall(api.nvim_set_current_win, origin_win)
        end
      end
    end
  else
    safe.del_buf(buf)
  end
end

--- Switch a readonly file-link buffer to editable mode after explicit confirmation.
function M.enable_edit(buf, opts)
  opts = safe.tbl(opts)
  buf = buf or api.nvim_get_current_buf()
  if not safe.buf_ok(buf) then
    return false
  end
  local st = opened_buffers[buf]
  local is_link_buf = (st ~= nil) or (vim.b[buf].mh_file_link_readonly ~= nil)
  if not is_link_buf then
    notify('current buffer is not a file-link buffer', vim.log.levels.WARN)
    return false
  end
  if vim.bo[buf].modifiable == true and vim.bo[buf].readonly == false and vim.b[buf].mh_file_link_readonly == false then
    notify('buffer is already in edit mode', vim.log.levels.INFO)
    return true
  end

  local raw_path = (st and st.path) or vim.b[buf].mh_file_link_path or api.nvim_buf_get_name(buf)
  local denied, reason, real = M.is_denied(raw_path)
  if denied then
    notify('refusing to edit restricted path (' .. safe.str(reason) .. ')', vim.log.levels.ERROR)
    return false
  end

  local ws = opts.workspace_root or config.workspace_root or (st and st.workspace_root) or vim.fn.getcwd()
  local outside, real_root = is_outside_workspace(real, ws)

  local msg
  if outside then
    msg = ('WARNING: This file is OUTSIDE the workspace (%s).\nSwitch %s to editable mode?'):format(
      real_root,
      real
    )
  else
    msg = ('Switch %s to editable mode?'):format(real)
  end

  local confirm_fn = opts.confirm
    or (st and st.confirm)
    or config.confirm
    or (_G.mini_harness and _G.mini_harness.confirm)
  local accepted = false
  if type(confirm_fn) == 'function' then
    local ok_c, res = safe.call(confirm_fn, msg)
    accepted = ok_c and res == true
  else
    local ok_c, choice = pcall(vim.fn.confirm, msg, '&No\n&Yes', 1)
    accepted = ok_c and choice == 2
  end

  if not accepted then
    notify('kept buffer read-only', vim.log.levels.INFO)
    return false
  end

  safe.set_bo(buf, 'readonly', false)
  safe.set_bo(buf, 'modifiable', true)
  vim.b[buf].mh_file_link_readonly = false
  if st then
    st.outside_workspace = outside
  end
  for _, tab in ipairs(api.nvim_list_tabpages()) do
    local meta = vim.t[tab].mh_file_link
    if type(meta) == 'table' and meta.buf == buf then
      meta.readonly = false
      vim.t[tab].mh_file_link = meta
    end
  end
  pcall(vim.keymap.del, 'n', 'e', { buffer = buf })
  pcall(vim.keymap.del, 'n', 'q', { buffer = buf })
  notify('edit mode enabled for ' .. vim.fs.basename(real), vim.log.levels.INFO)
  return true
end

function M.register_commands()
  if commands_registered then
    return
  end
  commands_registered = true
  pcall(api.nvim_create_user_command, 'MhEditFile', safe.wrap(function()
    M.enable_edit()
  end, 'command :MhEditFile'), {
    desc = 'mini-harness: switch readonly file-link buffer to edit mode',
  })
end

local function bind_buffer_keymaps(buf)
  vim.keymap.set('n', 'e', safe.wrap(function()
    M.enable_edit(buf)
  end, 'file_link edit'), {
    buffer = buf,
    silent = true,
    nowait = true,
    desc = 'enable edit mode (with confirmation)',
  })
  vim.keymap.set('n', 'q', safe.wrap(function()
    close_readonly_view(buf)
  end, 'file_link close'), {
    buffer = buf,
    silent = true,
    nowait = true,
    desc = 'close readonly file-link tab',
  })
end

local function validate_open_target(target)
  if type(target) == 'string' then
    local parsed, err = M.parse_uri(target)
    if not parsed then
      notify(err or 'invalid file link', vim.log.levels.WARN)
      return nil
    end
    target = parsed
  elseif type(target) ~= 'table' then
    notify('invalid file link target', vim.log.levels.WARN)
    return nil
  end

  if target.uri ~= nil and target.path == nil then
    local parsed, err = M.parse_uri(target.uri)
    if not parsed then
      notify(err or 'invalid file link', vim.log.levels.WARN)
      return nil
    end
    target = parsed
  end

  if type(target.path) ~= 'string' or target.path == '' then
    notify('missing file path in link', vim.log.levels.WARN)
    return nil
  end
  if target.line_error then
    notify(target.line_error, vim.log.levels.WARN)
    return nil
  end

  if target.line ~= nil then
    local ln = tonumber(target.line)
    if not ln or ln < 1 or math.floor(ln) ~= ln then
      notify('invalid line number: ' .. safe.str(target.line), vim.log.levels.WARN)
      return nil
    end
    target.line = ln
  end
  if target.end_line ~= nil then
    local en = tonumber(target.end_line)
    if not en or en < 1 or math.floor(en) ~= en or (target.line and en < target.line) then
      notify('invalid line range', vim.log.levels.WARN)
      return nil
    end
    target.end_line = en
  end
  return target
end

--- Open a parsed link table or `file://` URI in a new readonly tabpage.
function M.open(target, opts)
  opts = safe.tbl(opts)
  local parsed = validate_open_target(target)
  if not parsed then
    return false
  end

  local denied, reason, real = M.is_denied(parsed.path)
  if denied then
    notify('refusing to open restricted path (' .. safe.str(reason) .. '): ' .. parsed.path, vim.log.levels.ERROR)
    return false
  end

  local stat = uv().fs_stat(real)
  if not stat then
    notify('file does not exist: ' .. parsed.path, vim.log.levels.WARN)
    return false
  end
  if stat.type == 'directory' then
    notify('cannot open directory: ' .. parsed.path, vim.log.levels.WARN)
    return false
  end
  if stat.type ~= 'file' then
    notify('not a regular file: ' .. parsed.path, vim.log.levels.WARN)
    return false
  end
  if stat.size and stat.size > MAX_FILE then
    notify('file is too large to open: ' .. parsed.path, vim.log.levels.ERROR)
    return false
  end

  local fd, open_err = uv().fs_open(real, 'r', 0)
  if not fd then
    notify('cannot read file (' .. safe.str(open_err) .. '): ' .. parsed.path, vim.log.levels.ERROR)
    return false
  end
  pcall(uv().fs_close, fd)

  local origin_tab = api.nvim_get_current_tabpage()
  local origin_win = api.nvim_get_current_win()
  local prev_modeline = vim.o.modeline
  pcall(function()
    vim.o.modeline = false
  end)

  vim.cmd('tabnew')
  local tab = api.nvim_get_current_tabpage()
  local placeholder = api.nvim_get_current_buf()
  safe.set_bo(placeholder, 'bufhidden', 'wipe')
  local ok_edit, err_edit = pcall(vim.cmd, 'silent! noswapfile keepalt edit ' .. vim.fn.fnameescape(real))
  pcall(function()
    vim.o.modeline = prev_modeline
  end)

  if not ok_edit then
    pcall(vim.cmd, 'tabclose!')
    if api.nvim_tabpage_is_valid(origin_tab) then
      pcall(api.nvim_set_current_tabpage, origin_tab)
    end
    notify('failed to open file: ' .. safe.str(err_edit), vim.log.levels.ERROR)
    return false
  end

  local buf = api.nvim_get_current_buf()
  local win = api.nvim_get_current_win()

  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'swapfile', false)
  if not vim.bo[buf].modified then
    safe.set_bo(buf, 'readonly', true)
    safe.set_bo(buf, 'modifiable', false)
    vim.b[buf].mh_file_link_readonly = true
  end

  pcall(function()
    local ft = vim.filetype and vim.filetype.match({ buf = buf, filename = real })
    if type(ft) == 'string' and ft ~= '' and vim.bo[buf].syntax == '' then
      local prev_errmsg = vim.v.errmsg
      pcall(function()
        vim.bo[buf].syntax = ft
      end)
      if vim.v.errmsg ~= prev_errmsg and vim.v.errmsg:find('ShFoldIfDoFor', 1, true) then
        vim.v.errmsg = prev_errmsg
      end
    end
  end)

  safe.set_wo(win, 'number', true)

  local ws = opts.workspace_root or config.workspace_root or vim.fn.getcwd()
  local outside = is_outside_workspace(real, ws)
  vim.b[buf].mh_file_link_path = real
  vim.b[buf].mh_file_link_outside = outside
  vim.t[tab].mh_file_link = {
    buf = buf,
    path = real,
    label = (type(parsed.label) == 'string' and parsed.label ~= '') and parsed.label or vim.fs.basename(real),
    readonly = vim.b[buf].mh_file_link_readonly == true,
  }

  clear_target_highlight(buf)
  opened_buffers[buf] = {
    path = real,
    origin_tab = origin_tab,
    origin_win = origin_win,
    workspace_root = ws,
    outside_workspace = outside,
    confirm = opts.confirm,
  }
  local cleanup_grp = safe.augroup('mh_file_link_buf_' .. buf)
  api.nvim_create_autocmd('BufWipeout', {
    group = cleanup_grp,
    buffer = buf,
    once = true,
    callback = safe.wrap(function()
      clear_target_highlight(buf)
      opened_buffers[buf] = nil
    end, 'file_link wipeout'),
  })

  if vim.b[buf].mh_file_link_readonly == true then
    bind_buffer_keymaps(buf)
  end
  M.register_commands()

  local line_count = math.max(1, api.nvim_buf_line_count(buf))
  if parsed.line then
    local target_line = parsed.line
    if target_line > line_count then
      target_line = line_count
      notify(
        ('line %d out of bounds (%d lines); clamped to line %d'):format(parsed.line, line_count, target_line),
        vim.log.levels.WARN
      )
    end
    local target_end = parsed.end_line or target_line
    if target_end > line_count then
      target_end = line_count
    end
    if target_end < target_line then
      target_end = target_line
    end
    safe.set_cursor(win, { target_line, math.max(0, (parsed.col or 1) - 1) })
    pcall(api.nvim_win_call, win, function()
      vim.cmd('normal! zz')
    end)
    highlight_target_range(buf, target_line, target_end, opts.highlight_ms or config.highlight_ms)
  else
    safe.set_cursor(win, { 1, 0 })
    clear_target_highlight(buf)
  end

  return true, {
    buf = buf,
    win = win,
    tab = tab,
    path = real,
    outside_workspace = outside,
  }
end

function M.open_uri(uri, opts)
  return M.open(uri, opts)
end

M.ensure_highlights()
M.register_commands()

return M
