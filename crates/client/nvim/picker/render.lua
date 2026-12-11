-- List pane rendering: rows, backend headers with account pill and quota hint.
local mh_root = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p')))
local safe = package.loaded['mh.safe'] or dofile(mh_root .. '/safe.lua')
package.loaded['mh.safe'] = safe

local model = safe.load('picker/model')

local M = {}

local MAX_ROWS = 200
local HEADER_LABEL_WIDTH = 16

vim.api.nvim_set_hl(0, 'MhPickerMatch', { link = 'Search', default = true })
vim.api.nvim_set_hl(0, 'MhPickerWarn', { link = 'DiagnosticWarn', default = true })

-- Volt is optional: the picker must also run under `nvim --clean -u NONE`.
-- Try to initialize its palette once, then fall back to plain Neovim float
-- groups when the plugin is not on the runtimepath.
local volt_highlights = { active = false }

local function setup_highlights()
  local loaded = pcall(require, 'volt.highlights')
  volt_highlights.active = loaded
    and vim.fn.hlexists('ExDarkBg') == 1
    and vim.fn.hlexists('ExDarkBorder') == 1

  local function link(name, volt_group, fallback)
    vim.api.nvim_set_hl(0, name, {
      link = volt_highlights.active and volt_group or fallback,
      default = true,
    })
  end

  link('MhPickerNormal', 'ExDarkBg', 'NormalFloat')
  link('MhPickerBorder', 'ExDarkBorder', 'FloatBorder')
  link('MhPickerSelection', 'ExBlack2Bg', 'CursorLine')
  link('MhPickerHeader', 'ExBlue', 'Title')
  link('MhPickerHeaderIcon', 'ExYellow', 'Title')
  link('MhPickerReasoning', 'ExLightGrey', 'Comment')
  link('MhPickerReasoningActive', 'ExGreen', 'Visual')
end

setup_highlights()

local function one_line(text)
  return (text:gsub('[\r\n]', ' '))
end

--- Account shown in a header pill, and whether it differs from the committed one.
function M.shown_account(p, entry)
  local committed = model.committed(entry.group)
  local pending = p.pending[model.backend_of(entry) or '']
  return pending or committed, pending ~= nil and pending ~= committed
end

-- Returns the header line and the highlight spans of its pill and warning.
local function header_line(p, entry)
  local line = (entry.folded and '▸ ' or '▾ ') .. one_line(entry.label)
  local spans = {}
  if not (entry.focusable and entry.group) then
    return line, spans
  end
  local name, pending = M.shown_account(p, entry)
  local target = safe.str(entry.group.auto_target)
  local pill_text = name
  if pending then
    pill_text = name .. '*'
  elseif name == 'auto' and target ~= '' then
    pill_text = 'auto → ' .. target
  end
  local pill = '‹ ' .. one_line(pill_text) .. ' ›'
  line = line .. string.rep(' ', math.max(2, HEADER_LABEL_WIDTH - vim.fn.strdisplaywidth(entry.label)))
  spans[#spans + 1] = {
    start = #line,
    finish = #line + #pill,
    hl = pending and 'MhPickerReasoningActive' or 'MhPickerReasoning',
  }
  line = line .. pill

  local account_name = name == 'auto' and target or name
  local account = model.account(entry.group, account_name)
  if account and account.exhausted == true then
    line = line .. ' '
    spans[#spans + 1] = { start = #line, finish = #line + #'⚠', hl = 'MhPickerWarn' }
    line = line .. '⚠'
  end
  return line, spans
end

function M.render(p)
  if p.closed or not safe.buf_ok(p.list_buf) then
    return
  end
  local total = #p.full
  local rows = math.min(MAX_ROWS, total)
  if total == 0 then
    safe.set_lines(p.list_buf, 0, -1, { '  (no matches)' })
    pcall(vim.api.nvim_buf_clear_namespace, p.list_buf, p.ns, 0, -1)
    p.offset = 0
    return
  end
  p.index = model.clamp(p.index, 1, total)
  if not model.is_selectable(p.full[p.index]) then
    p.index = model.find_selectable(p.full, p.index, 1) or model.find_selectable(p.full, p.index, -1) or p.index
  end
  if p.index < p.offset + 1 then
    p.offset = p.index - 1
  elseif p.index > p.offset + rows then
    p.offset = p.index - rows
  end
  p.offset = model.clamp(p.offset, 0, math.max(0, total - rows))

  local has_headers = model.has_headers(p.full)
  local header_hl
  local header_icon_hl
  if volt_highlights.active then
    header_hl = 'MhPickerHeader'
    header_icon_hl = 'MhPickerHeaderIcon'
  else
    header_hl = vim.fn.hlexists('MhAssistant') == 1 and 'MhAssistant' or 'Title'
  end
  local lines, marks = {}, {}
  local function mark(row, start, finish, hl, priority)
    marks[#marks + 1] = { row = row, start = start, finish = finish, hl = hl, priority = priority }
  end
  for i = p.offset + 1, p.offset + rows do
    local entry = p.full[i]
    local row = #lines
    if entry.header then
      local line, spans = header_line(p, entry)
      lines[#lines + 1] = line
      local title_end = spans[1] and spans[1].start or #line
      mark(row, 0, title_end, header_hl)
      if header_icon_hl then
        mark(row, 0, math.min(4, title_end), header_icon_hl, 10)
      end
      for _, span in ipairs(spans) do
        mark(row, span.start, span.finish, span.hl)
      end
    else
      local prefix
      if has_headers then
        prefix = (i == p.index) and '  ▸ ' or '    '
      else
        prefix = (i == p.index) and '▸ ' or '  '
      end
      local marker = model.is_current(entry, p.opts) and ' *' or ''
      local body = entry.label .. marker
      if entry.detail ~= '' then
        body = body .. '  ' .. entry.detail
      end
      body = one_line(body)
      lines[#lines + 1] = prefix .. body
      if p.query ~= '' then
        for _, span in ipairs(model.match_positions(p.query, body)) do
          mark(row, #prefix + span[1] - 1, #prefix + span[2], 'MhPickerMatch')
        end
      end
    end
  end
  safe.set_lines(p.list_buf, 0, -1, lines)
  pcall(vim.api.nvim_buf_clear_namespace, p.list_buf, p.ns, 0, -1)
  for _, m in ipairs(marks) do
    pcall(vim.api.nvim_buf_set_extmark, p.list_buf, p.ns, m.row, m.start, {
      end_col = m.finish,
      hl_group = m.hl,
      priority = m.priority,
    })
  end
  safe.set_cursor(p.list_win, { p.index - p.offset, 0 })
  safe.set_wo(p.list_win, 'winbar', (('%s  %d/%d'):format(p.title, p.index, total)))
end

return M
