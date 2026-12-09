-- Interactive nvzone/volt-powered floating Dashboard & Settings UI for mini_harness.
local M = {}

local api = vim.api

local ok_volt, volt = pcall(require, 'volt')
local ok_ui, volt_ui = pcall(require, 'volt.ui')
local ok_volt_state, volt_state = pcall(require, 'volt.state')
local ok_volt_events, volt_events = pcall(require, 'volt.events')
local ok_volt_utils, volt_utils = pcall(require, 'volt.utils')

local TAB_NAMES = {
  '1 Overview',
  '2 Fleet & Pairing',
  '3 Main & Schedules',
  '4 Projects & Modes',
  '5 Accounts & Quotas',
  '6 Security & Skills',
  '7 Settings',
}
-- Short labels used for inactive tabs when the full bar does not fit.
local TAB_SHORT = { '1', '2 Fleet', '3 Main', '4 Proj', '5 Acct', '6 Sec', '7 Set' }
local TAB_ALIASES = {
  overview = 1,
  fleet = 2,
  workers = 2,
  pairing = 2,
  pairings = 2,
  main = 3,
  schedules = 3,
  projects = 4,
  modes = 4,
  accounts = 5,
  quotas = 5,
  security = 6,
  skills = 6,
  settings = 7,
}

local function load_module(name)
  local src = debug.getinfo(1, 'S').source:sub(2)
  local dir = src:gsub('[^/]+$', '')
  local ok, mod = pcall(dofile, dir .. 'dashboard/' .. name .. '.lua')
  if ok then
    return mod
  end
  local ok_req, req = pcall(require, 'dashboard.' .. name)
  if ok_req then
    return req
  end
  vim.notify('volt_dashboard: cannot load dashboard/' .. name .. ': ' .. tostring(mod), vim.log.levels.ERROR)
  return {}
end

local util = load_module('util')
local fleet = load_module('fleet')
local main_tab = load_module('main')
local accounts_tab = load_module('accounts')
local security_tab = load_module('security')
local settings_tab = load_module('settings')

local FALLBACK_HLS = {
  ExDarkBg = 'NormalFloat',
  ExDarkBorder = 'FloatBorder',
  ExBlack2Bg = 'CursorLine',
  ExBlack2Border = 'FloatBorder',
  ExBlack3Bg = 'Visual',
  ExBlack3Border = 'FloatBorder',
  ExRed = 'DiagnosticError',
  ExYellow = 'DiagnosticWarn',
  ExBlue = 'Function',
  ExGreen = 'DiagnosticOk',
  ExLightGrey = 'Comment',
  CommentFg = 'Comment',
  ExInactive = 'Comment',
  MhDashTitle = 'Title',
  MhDashBorder = 'FloatBorder',
  MhDashButton = 'Function',
  MhDashButtonActive = 'Search',
}

local state = {
  buf = nil,
  win = nil,
  ns = api.nvim_create_namespace('mh_volt_dashboard'),
  origin_win = nil,
  active_tab = 1,
  width = 76,
  height = 22,
  xpad = 2,
  opts = {},
  snapshot = {},
  mapping_cfg = nil,
  closing = false,
}

local function ensure_highlights()
  pcall(require, 'volt.highlights')
  for group, target in pairs(FALLBACK_HLS) do
    local ok_get, existing = pcall(api.nvim_get_hl, 0, { name = group })
    if not ok_get or type(existing) ~= 'table' or vim.tbl_isempty(existing) then
      pcall(api.nvim_set_hl, 0, group, { link = target, default = true })
    end
  end
end

ensure_highlights()

local function is_valid_buf(buf)
  return type(buf) == 'number' and api.nvim_buf_is_valid(buf)
end

local function is_valid_win(win)
  return type(win) == 'number' and api.nvim_win_is_valid(win)
end

local function merge_snapshot(base, patch)
  local out = vim.deepcopy(type(base) == 'table' and base or {})
  if type(patch) ~= 'table' then
    return out
  end
  for k, v in pairs(patch) do
    if (k == 'settings' or k == 'log' or k == 'log_stats' or k == 'panels') and type(v) == 'table' and type(out[k]) == 'table' then
      for sub_k, sub_v in pairs(v) do
        out[k][sub_k] = vim.deepcopy(sub_v)
      end
    else
      out[k] = vim.deepcopy(v)
    end
  end
  return out
end

local function first_defined(...)
  for i = 1, select('#', ...) do
    local v = select(i, ...)
    if v ~= nil and v ~= '' then
      return v
    end
  end
  return nil
end

local function format_value(val, fallback)
  if val == nil or val == '' then
    return fallback or '—'
  end
  if type(val) == 'boolean' then
    return val and 'on' or 'off'
  end
  return tostring(val)
end

local function clamp(n, lo, hi)
  if n < lo then
    return lo
  end
  if n > hi then
    return hi
  end
  return n
end

local function to_percent(val)
  if type(val) ~= 'number' then
    return nil
  end
  if val >= 0 and val <= 1 then
    return clamp(math.floor(val * 100 + 0.5), 0, 100)
  end
  return clamp(math.floor(val + 0.5), 0, 100)
end

local function get_setting(key)
  return settings_tab.get_setting(state.snapshot, key)
end

local function set_setting_local(key, val)
  state.snapshot[key] = val
  if type(state.snapshot.settings) == 'table' then
    state.snapshot.settings[key] = val
  end
end

local function get_mode()
  local snap = state.snapshot
  return tostring(first_defined(snap.mode, snap.permission_mode, 'auto-read'))
end

local function set_mode_local(mode)
  state.snapshot.mode = mode
  state.snapshot.permission_mode = mode
end

local function truncate(text, max_w)
  text = tostring(text or '')
  if max_w <= 3 or api.nvim_strwidth(text) <= max_w then
    return text
  end
  local chars = vim.fn.strcharpart(text, 0, math.max(1, max_w - 1))
  return chars .. '…'
end

local function invoke_cb(cb, ...)
  if type(cb) == 'function' then
    local ok, err = pcall(cb, ...)
    if not ok then
      vim.notify('volt_dashboard: ' .. tostring(err), vim.log.levels.WARN)
    end
  end
end

local render

local function focus_first_clickable()
  if not is_valid_win(state.win) or not is_valid_buf(state.buf) then
    return
  end
  local v = ok_volt_state and volt_state[state.buf]
  if not v or type(v.clickables) ~= 'table' then
    return
  end
  -- Prefer first clickable below the 2-row tab header when present.
  local best_row, best_col
  local fallback_row, fallback_col
  local rows = {}
  for r, items in pairs(v.clickables) do
    if type(items) == 'table' and #items > 0 then
      rows[#rows + 1] = r
    end
  end
  table.sort(rows)
  for _, r in ipairs(rows) do
    local first = v.clickables[r][1]
    if not fallback_row then
      fallback_row, fallback_col = r, first.col_start
    end
    if r > 2 then
      best_row, best_col = r, first.col_start
      break
    end
  end
  local target_row = best_row or fallback_row or 1
  local target_col = best_col or fallback_col or 0
  local line_count = api.nvim_buf_line_count(state.buf)
  target_row = clamp(target_row, 1, math.max(1, line_count))
  pcall(api.nvim_win_set_cursor, state.win, { target_row, target_col })
end

local function preserve_or_fix_cursor()
  if not is_valid_win(state.win) or not is_valid_buf(state.buf) then
    return
  end
  local line_count = api.nvim_buf_line_count(state.buf)
  local cur = api.nvim_win_get_cursor(state.win)
  local row = clamp(cur[1], 1, math.max(1, line_count))
  local line = api.nvim_buf_get_lines(state.buf, row - 1, row, false)[1] or ''
  local col = clamp(cur[2], 0, math.max(0, #line - 1))
  pcall(api.nvim_win_set_cursor, state.win, { row, col })
end

-- Shared context handed to the dashboard/*.lua section builders and key handlers.
-- `admin(method, params)` forwards to `opts.on_admin`, which owns the actual RPC
-- (secrets such as pair codes travel only in `params` and must be masked by the logger).
local ctx = { state = state, ui = volt_ui, util = util }

function ctx.admin(method, params)
  if type(state.opts.on_admin) ~= 'function' then
    vim.notify('mini-harness: admin RPC unavailable (' .. tostring(method) .. ')', vim.log.levels.WARN)
    return
  end
  invoke_cb(state.opts.on_admin, method, params or {})
end

-- Per-tab data loaders, run when a tab becomes active.
local function on_enter_tab(idx)
  if idx == 2 then
    fleet.on_enter(ctx)
  elseif idx == 3 then
    main_tab.on_enter_main(ctx)
  elseif idx == 4 then
    main_tab.on_enter_projects(ctx)
  elseif idx == 5 then
    accounts_tab.on_enter(ctx)
  end
end

-- Key handlers for the active tab: lhs -> fn(ctx, clickable_actions).
local function tab_keys(idx)
  if idx == 2 then
    return fleet.keys
  elseif idx == 3 then
    return main_tab.keys
  elseif idx == 4 then
    return main_tab.projects_keys
  elseif idx == 5 then
    return accounts_tab.keys
  end
  return {}
end

local function switch_tab(idx)
  if type(idx) ~= 'number' then
    return
  end
  idx = ((idx - 1) % #TAB_NAMES) + 1
  if state.active_tab == idx then
    return
  end
  state.active_tab = idx
  render()
  focus_first_clickable()
  on_enter_tab(idx)
end

local function make_button(label, hl, on_click)
  return {
    '[' .. label .. ']',
    hl or 'MhDashButton',
    {
      click = on_click,
    },
  }
end

local function build_tabs_section()
  return {
    name = 'tabs',
    lines = function()
      local inner_w = math.max(20, state.width - (state.xpad * 2))
      -- Seven boxed tabs never fit; use a one-row bar. When the full labels exceed the
      -- width, inactive tabs collapse to short labels (active tab keeps its full name).
      local function total_width(labels)
        local w = 0
        for _, l in ipairs(labels) do
          w = w + api.nvim_strwidth(l) + 2
        end
        return w + (#labels - 1)
      end
      local labels = TAB_NAMES
      if total_width(labels) > inner_w then
        labels = {}
        for i, name in ipairs(TAB_NAMES) do
          labels[i] = (i == state.active_tab) and name or TAB_SHORT[i]
        end
      end
      local row = {}
      for i, label in ipairs(labels) do
        local idx = i
        row[#row + 1] = {
          ' ' .. label .. ' ',
          (i == state.active_tab) and 'MhDashButtonActive' or 'CommentFg',
          {
            click = function()
              switch_tab(idx)
            end,
          },
        }
        if i < #labels then
          row[#row + 1] = { ' ' }
        end
      end
      return { row, volt_ui.separator('─', inner_w, 'CommentFg') }
    end,
  }
end

local function build_overview_sections(inner_w)
  local sections = {}

  sections[#sections + 1] = {
    name = 'overview_table',
    lines = function()
      local snap = state.snapshot
      local log_info = type(snap.log) == 'table' and snap.log or (type(snap.log_stats) == 'table' and snap.log_stats or {})
      local err_count = tonumber(first_defined(snap.log_errors, log_info.error, log_info.errors, log_info.error_count)) or 0
      local warn_count = tonumber(first_defined(snap.log_warnings, log_info.warn, log_info.warnings, log_info.warn_count)) or 0

      local workers_val = first_defined(snap.active_workers, snap.workers_count, snap.workers)
      local workers_count = type(workers_val) == 'table' and #workers_val or (tonumber(workers_val) or 0)

      local max_val_w = math.max(16, math.floor(inner_w * 0.5))
      local tbl = {
        { 'Field', 'Value' },
        { 'Backend', truncate(format_value(first_defined(snap.backend, snap.target, snap.provider)), max_val_w) },
        { 'Model', truncate(format_value(snap.model), max_val_w) },
        { 'Reasoning', truncate(format_value(first_defined(snap.reasoning, snap.reasoning_effort, snap.thinking)), max_val_w) },
        { 'Permission Mode', truncate(get_mode(), max_val_w) },
        { 'Session ID', truncate(format_value(first_defined(snap.session_id, snap.session)), max_val_w) },
        { 'Active Workers', tostring(workers_count) },
        {
          'Log Errors / Warnings',
          {
            { tostring(err_count) .. ' err', err_count > 0 and 'ExRed' or 'ExGreen' },
            { ' / ', 'CommentFg' },
            { tostring(warn_count) .. ' warn', warn_count > 0 and 'ExYellow' or 'CommentFg' },
          },
        },
      }
      return volt_ui.table(tbl, inner_w, 'ExBlue')
    end,
  }

  local snap = state.snapshot
  local cache_pct = to_percent(first_defined(snap.cache_hit_pct, snap.cache_hit_percent, snap.cache_hit_rate, snap.cache_hit))
  local context_pct = to_percent(first_defined(snap.context_pct, snap.context_percent, snap.context_usage, snap.context_ratio))
  if context_pct == nil and type(snap.tokens) == 'number' and type(snap.context_window or snap.max_tokens) == 'number' then
    local cap = snap.context_window or snap.max_tokens
    if cap > 0 then
      context_pct = clamp(math.floor((snap.tokens / cap) * 100 + 0.5), 0, 100)
    end
  end

  if cache_pct ~= nil or context_pct ~= nil then
    sections[#sections + 1] = {
      name = 'overview_progress',
      lines = function()
        local lines = {}
        local bar_w = math.max(12, math.min(36, inner_w - 26))
        if cache_pct ~= nil then
          local bar = volt_ui.progressbar({
            w = bar_w,
            val = cache_pct,
            icon = { on = '━', off = '─' },
            hl = { on = 'ExGreen', off = 'CommentFg' },
          })
          lines[#lines + 1] = {
            { 'Cache Hit    ', 'CommentFg' },
            bar[1],
            bar[2],
            { string.format(' %3d%%', cache_pct), 'ExGreen' },
          }
        end
        if context_pct ~= nil then
          local bar_hl = context_pct >= 85 and 'ExRed' or (context_pct >= 65 and 'ExYellow' or 'ExBlue')
          local bar = volt_ui.progressbar({
            w = bar_w,
            val = context_pct,
            icon = { on = '━', off = '─' },
            hl = { on = bar_hl, off = 'CommentFg' },
          })
          lines[#lines + 1] = {
            { 'Context Use  ', 'CommentFg' },
            bar[1],
            bar[2],
            { string.format(' %3d%%', context_pct), bar_hl },
          }
        end
        return lines
      end,
    }
  end

  if util.admin_enabled(snap) then
    sections[#sections + 1] = {
      name = 'overview_quota',
      lines = function()
        local summary, level = accounts_tab.summary_line(state.snapshot)
        local row = { { 'Accounts & Quotas  ', 'MhDashTitle' } }
        if summary and summary ~= '' then
          row[#row + 1] = { tostring(summary), util.quota_level_hl(level) }
        else
          row[#row + 1] = { '(no quota data — open tab 5)', 'CommentFg' }
        end
        return { { { '' } }, row }
      end,
    }
  end

  sections[#sections + 1] = {
    name = 'overview_actions',
    lines = function()
      return {
        {
          make_button('Switch Model', 'ExBlue', function()
            invoke_cb(state.opts.on_model)
          end),
          { '  ' },
          make_button('Switch Mode', 'ExYellow', function()
            invoke_cb(state.opts.on_mode)
          end),
          { '  ' },
          make_button('Open Debug Logs', 'ExGreen', function()
            invoke_cb(state.opts.on_debug)
          end),
          { '  ' },
          make_button('Close', 'ExRed', function()
            M.close()
          end),
        },
      }
    end,
  }

  return sections
end

local function toggle_setting(key)
  local next_val = not get_setting(key)
  set_setting_local(key, next_val)
  render()
  preserve_or_fix_cursor()
  invoke_cb(state.opts.on_toggle, key, next_val)
end

local function select_mode(mode)
  set_mode_local(mode)
  render()
  preserve_or_fix_cursor()
  invoke_cb(state.opts.on_mode_set, mode)
end

ctx.toggle_setting = toggle_setting
ctx.select_mode = select_mode

local function build_layout()
  local inner_w = math.max(20, state.width - (state.xpad * 2))
  local layout = { build_tabs_section() }
  local body
  local tab = state.active_tab
  if tab == 1 then
    body = build_overview_sections(inner_w)
  elseif tab == 2 then
    body = fleet.build_fleet_sections(inner_w, state, ctx)
  elseif tab == 3 then
    body = main_tab.build_main_sections(inner_w, state, ctx)
  elseif tab == 4 then
    body = main_tab.build_projects_sections(inner_w, state, ctx)
  elseif tab == 5 then
    body = accounts_tab.build_accounts_sections(inner_w, state, ctx)
  elseif tab == 6 then
    body = security_tab.build_security_sections(inner_w, state, ctx)
  else
    body = settings_tab.build_settings_sections(inner_w, state, ctx)
  end
  for _, sec in ipairs(body) do
    layout[#layout + 1] = sec
  end
  return layout
end

render = function()
  if not ok_volt or not ok_ui then
    return
  end
  if not is_valid_buf(state.buf) then
    return
  end
  local buf = state.buf
  local layout = build_layout()
  volt.gen_data({
    {
      buf = buf,
      ns = state.ns,
      xpad = state.xpad,
      layout = layout,
    },
  })
  local v = ok_volt_state and volt_state[buf]
  local total_h = math.max(state.height, (v and v.h) or state.height)
  api.nvim_buf_clear_namespace(buf, state.ns, 0, -1)
  vim.bo[buf].modifiable = true
  volt.set_empty_lines(buf, total_h, state.width)
  volt.redraw(buf, 'all')
  vim.bo[buf].modifiable = false
end

local function cleanup(target_buf, opts)
  opts = opts or {}
  if state.closing then
    return
  end
  if target_buf ~= nil and state.buf ~= nil and target_buf ~= state.buf then
    return
  end
  if state.buf == nil and state.win == nil then
    return
  end
  state.closing = true

  local buf = state.buf
  local win = state.win
  local origin = state.origin_win
  local on_close = state.opts and state.opts.on_close

  state.buf = nil
  state.win = nil
  state.origin_win = nil
  state.mapping_cfg = nil

  if ok_volt_state and buf then
    volt_state[buf] = nil
  end
  if ok_volt_events and type(volt_events.bufs) == 'table' and buf then
    for i = #volt_events.bufs, 1, -1 do
      if volt_events.bufs[i] == buf then
        table.remove(volt_events.bufs, i)
      end
    end
  end

  if is_valid_win(win) then
    pcall(api.nvim_win_close, win, true)
  end
  if not opts.from_wipeout and is_valid_buf(buf) then
    pcall(api.nvim_buf_delete, buf, { force = true })
  end

  vim.g.nvmark_hovered = nil
  state.closing = false

  vim.schedule(function()
    if is_valid_win(origin) then
      pcall(api.nvim_set_current_win, origin)
    end
  end)

  if type(on_close) == 'function' then
    invoke_cb(on_close)
  end
end

local function row_clickables(buf, row)
  local v = ok_volt_state and volt_state[buf]
  local list = v and v.clickables and v.clickables[row]
  if type(list) ~= 'table' then
    return {}
  end
  return list
end

local function trigger_clickable_item(item)
  if not item or not item.actions then
    return false
  end
  local actions = item.actions
  local fn = type(actions) == 'table' and actions.click or actions
  if type(fn) == 'function' then
    fn()
    return true
  elseif type(fn) == 'string' then
    vim.cmd(fn)
    return true
  end
  return false
end

local function activate_at_cursor(buf)
  if not is_valid_win(state.win) or not is_valid_buf(buf) then
    return
  end
  local pos = api.nvim_win_get_cursor(state.win)
  local row, col = pos[1], pos[2]
  local list = row_clickables(buf, row)
  if #list == 0 then
    return
  end
  for _, item in ipairs(list) do
    if item.col_start <= col and item.col_end >= col then
      trigger_clickable_item(item)
      return
    end
  end
  -- Fall back to first clickable on the row (e.g. cursor at col 0 on a checkbox or worker row).
  trigger_clickable_item(list[1])
end

local function move_row_clickable(buf, step)
  if not is_valid_win(state.win) or not is_valid_buf(buf) then
    return
  end
  local v = ok_volt_state and volt_state[buf]
  if not v or type(v.clickables) ~= 'table' then
    return
  end
  local cur_row = api.nvim_win_get_cursor(state.win)[1]
  local rows = {}
  for r, items in pairs(v.clickables) do
    if type(items) == 'table' and #items > 0 then
      rows[#rows + 1] = r
    end
  end
  table.sort(rows)
  if #rows == 0 then
    return
  end
  local target_row
  if step > 0 then
    for _, r in ipairs(rows) do
      if r > cur_row then
        target_row = r
        break
      end
    end
    target_row = target_row or rows[1]
  else
    for i = #rows, 1, -1 do
      if rows[i] < cur_row then
        target_row = rows[i]
        break
      end
    end
    target_row = target_row or rows[#rows]
  end
  local first = v.clickables[target_row][1]
  pcall(api.nvim_win_set_cursor, state.win, { target_row, first.col_start })
end

local function move_col_clickable(buf, step)
  if not is_valid_win(state.win) or not is_valid_buf(buf) then
    return
  end
  local pos = api.nvim_win_get_cursor(state.win)
  local row, col = pos[1], pos[2]
  local list = row_clickables(buf, row)
  if #list == 0 then
    return
  end
  local idx = 1
  for i, item in ipairs(list) do
    if item.col_start <= col and item.col_end >= col then
      idx = i
      break
    end
  end
  local next_idx = ((idx - 1 + step) % #list) + 1
  pcall(api.nvim_win_set_cursor, state.win, { row, list[next_idx].col_start })
end

local function setup_keymaps_and_autocmds(buf)
  volt_events.add(buf)

  state.mapping_cfg = {
    bufs = { buf },
    winclosed_event = true,
    after_close = function()
      cleanup(buf)
    end,
  }
  volt.mappings(state.mapping_cfg)

  local map_opts = { buffer = buf, silent = true, nowait = true }

  -- Tab switching: 1-7, <Tab>, <S-Tab>.
  for i = 1, #TAB_NAMES do
    vim.keymap.set('n', tostring(i), function()
      switch_tab(i)
    end, map_opts)
  end
  vim.keymap.set('n', '<Tab>', function()
    switch_tab(state.active_tab + 1)
  end, map_opts)
  vim.keymap.set('n', '<S-Tab>', function()
    switch_tab(state.active_tab - 1)
  end, map_opts)

  -- Keyboard activation & navigation within the active tab.
  vim.keymap.set('n', '<CR>', function()
    activate_at_cursor(buf)
  end, map_opts)
  vim.keymap.set('n', '<Space>', function()
    activate_at_cursor(buf)
  end, map_opts)
  vim.keymap.set('n', 'j', function()
    move_row_clickable(buf, 1)
  end, map_opts)
  vim.keymap.set('n', '<Down>', function()
    move_row_clickable(buf, 1)
  end, map_opts)
  vim.keymap.set('n', 'k', function()
    move_row_clickable(buf, -1)
  end, map_opts)
  vim.keymap.set('n', '<Up>', function()
    move_row_clickable(buf, -1)
  end, map_opts)
  vim.keymap.set('n', 'l', function()
    move_col_clickable(buf, 1)
  end, map_opts)
  vim.keymap.set('n', '<Right>', function()
    move_col_clickable(buf, 1)
  end, map_opts)
  vim.keymap.set('n', 'h', function()
    move_col_clickable(buf, -1)
  end, map_opts)
  vim.keymap.set('n', '<Left>', function()
    move_col_clickable(buf, -1)
  end, map_opts)
  -- Row-scoped action table (worker_id / pairing_id / schedule_id) under the cursor.
  local function actions_at_cursor()
    if not is_valid_win(state.win) then
      return nil
    end
    local row = api.nvim_win_get_cursor(state.win)[1]
    for _, item in ipairs(row_clickables(buf, row)) do
      if type(item.actions) == 'table' and (item.actions.worker_id or item.actions.pairing_id or item.actions.schedule_id) then
        return item.actions
      end
    end
    return nil
  end

  -- Tab-scoped keys (a/d/x/R/S/U/m/r). Mutating handlers always ask for confirmation
  -- themselves and are reachable only from these dashboard keymaps.
  for _, lhs in ipairs({ 'a', 'd', 'x', 'R', 'S', 'U', 'm', 'r' }) do
    vim.keymap.set('n', lhs, function()
      local handler = tab_keys(state.active_tab)[lhs]
      if type(handler) == 'function' then
        local ok, err = pcall(handler, ctx, actions_at_cursor())
        if not ok then
          vim.notify('volt_dashboard: ' .. tostring(err), vim.log.levels.WARN)
        end
      end
    end, map_opts)
  end

  -- Ensure clean teardown if wiped out externally.
  api.nvim_create_autocmd('BufWipeout', {
    buffer = buf,
    once = true,
    callback = function()
      cleanup(buf, { from_wipeout = true })
    end,
  })
end

function M.is_open()
  return is_valid_win(state.win) and is_valid_buf(state.buf)
end

function M.active_tab()
  return state.active_tab
end

function M.switch_tab(tab)
  if type(tab) == 'string' then
    tab = TAB_ALIASES[tab:lower()] or tonumber(tab)
  end
  if type(tab) == 'number' and M.is_open() then
    switch_tab(tab)
  end
  return state.active_tab
end

function M.update(snapshot)
  if type(snapshot) == 'table' then
    state.snapshot = merge_snapshot(state.snapshot, snapshot)
  end
  if not M.is_open() then
    return false
  end
  render()
  preserve_or_fix_cursor()
  return true
end

--- Stores an admin panel payload (`panel/update` data: accounts, pairings, main_config,
--- schedules, projects, tokens, audit, skills) and re-renders when open.
function M.set_panel(panel, data)
  if type(panel) ~= 'string' or type(data) ~= 'table' then
    return false
  end
  if type(state.snapshot.panels) ~= 'table' then
    state.snapshot.panels = {}
  end
  state.snapshot.panels[panel] = vim.deepcopy(data)
  if M.is_open() then
    render()
    preserve_or_fix_cursor()
  end
  return true
end

function M.close()
  if not state.buf and not state.win then
    return false
  end
  local cfg = state.mapping_cfg
  local buf = state.buf
  if cfg and ok_volt_utils and type(volt_utils.close) == 'function' then
    pcall(volt_utils.close, cfg)
  end
  cleanup(buf)
  return true
end

function M.open(opts)
  opts = opts or {}
  if not ok_volt or not ok_ui then
    vim.notify('mini_harness: volt UI runtime unavailable', vim.log.levels.WARN)
    return nil
  end

  ensure_highlights()

  local initial_snap = opts.snapshot or opts.status or {}
  if M.is_open() then
    state.opts = opts
    state.snapshot = merge_snapshot(state.snapshot, initial_snap)
    if opts.tab then
      M.switch_tab(opts.tab)
    else
      render()
    end
    pcall(api.nvim_set_current_win, state.win)
    return {
      buf = state.buf,
      win = state.win,
      close = M.close,
      update = M.update,
      switch_tab = M.switch_tab,
      set_panel = M.set_panel,
    }
  end

  state.origin_win = api.nvim_get_current_win()
  state.opts = opts
  state.snapshot = merge_snapshot({}, initial_snap)
  state.active_tab = clamp(tonumber(opts.tab) or 1, 1, #TAB_NAMES)
  state.closing = false

  local cols = vim.o.columns
  local lines = vim.o.lines
  state.width = math.max(20, math.min(96, cols - 6))
  state.height = math.max(10, math.min(24, lines - 6))
  local row = math.max(0, math.floor((lines - state.height) / 2))
  local col = math.max(0, math.floor((cols - state.width) / 2))

  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].modeline = false
  vim.bo[buf].filetype = 'VoltWindow'

  local win = api.nvim_open_win(buf, true, {
    relative = 'editor',
    width = state.width,
    height = state.height,
    row = row,
    col = col,
    border = 'rounded',
    style = 'minimal',
    title = ' mini_harness Dashboard ',
    title_pos = 'center',
    zindex = 60,
  })

  vim.wo[win].wrap = false
  vim.wo[win].number = false
  vim.wo[win].relativenumber = false
  vim.wo[win].signcolumn = 'no'
  vim.wo[win].cursorline = false
  pcall(function()
    vim.wo[win].winhighlight = 'NormalFloat:Normal,FloatBorder:MhDashBorder'
  end)

  state.buf = buf
  state.win = win

  render()

  if not vim.g.extmarks_events and ok_volt_events and type(volt_events.enable) == 'function' then
    pcall(volt_events.enable)
  end

  setup_keymaps_and_autocmds(buf)
  focus_first_clickable()
  on_enter_tab(state.active_tab)

  return {
    buf = buf,
    win = win,
    close = M.close,
    update = M.update,
    switch_tab = M.switch_tab,
    set_panel = M.set_panel,
  }
end

return M
