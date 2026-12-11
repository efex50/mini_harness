-- Tab 3: Main & Schedules, Tab 4: Projects & Modes.
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')

local M = {}

local first_defined, truncate, make_button = util.first_defined, util.truncate, util.make_button

local MAIN_MODES = { 'ask', 'auto-safe', 'auto-all' }

local function get_config(snap)
  local data = util.panel(snap, 'main_config')
  return safe.tbl(data.config), data
end

local function get_schedules(snap)
  local data = util.panel(snap, 'schedules')
  return util.records(data.schedules), data
end

local function fmt_interval(secs)
  secs = tonumber(secs)
  if not secs or secs <= 0 then
    return 'once'
  end
  if secs % 86400 == 0 then
    return (secs / 86400) .. 'd'
  elseif secs % 3600 == 0 then
    return (secs / 3600) .. 'h'
  elseif secs % 60 == 0 then
    return (secs / 60) .. 'm'
  end
  return secs .. 's'
end

local function mode_hl(mode)
  if mode == 'auto-all' then
    return 'ExRed'
  elseif mode == 'auto-safe' then
    return 'ExYellow'
  end
  return 'ExGreen'
end

--- Change the Main approval mode. Always confirmed; `auto-all` needs the typed word.
local function change_mode(ctx)
  local current = tostring(first_defined((get_config(ctx.state.snapshot)).approval_mode, '?'))
  local choice = vim.fn.confirm(
    'Main approval mode (current: ' .. current .. ')',
    '&ask\n&auto-safe\n&auto-all\n&Cancel',
    4
  )
  local mode = MAIN_MODES[choice]
  if not mode then
    return
  end
  if mode == current then
    vim.notify('mini-harness: approval mode already ' .. mode, vim.log.levels.INFO)
    return
  end
  if not util.confirm(string.format('Change Main approval mode: %s -> %s ?', current, mode)) then
    return
  end
  local params = { mode = mode }
  if mode == 'auto-all' then
    local typed = vim.fn.input('Type auto-all to confirm: ')
    if typed ~= 'auto-all' then
      vim.notify('mini-harness: auto-all not confirmed; mode unchanged', vim.log.levels.WARN)
      return
    end
    params.confirm = true
  end
  ctx.admin('admin/main_mode_set', params)
end

local function cancel_schedule(ctx, id)
  local target
  for _, s in ipairs((get_schedules(ctx.state.snapshot))) do
    if tostring(s.id) == tostring(id) then
      target = s
      break
    end
  end
  if not target then
    return
  end
  local msg = string.format('Cancel schedule "%s"?', tostring(first_defined(target.label, target.id)))
  if util.confirm(msg) then
    ctx.admin('admin/schedule_cancel', { id = target.id })
  end
end

local function refresh_main(ctx)
  ctx.admin('admin/main_config', {})
  ctx.admin('admin/schedules_list', {})
end

function M.build_main_sections(inner_w, state, ctx)
  local ui = ctx.ui
  if not util.admin_enabled(state.snapshot) then
    return util.admin_placeholder('Main & Schedules', inner_w, ui)
  end
  return {
    {
      name = 'main_status',
      lines = function()
        local snap = state.snapshot
        local cfg, data = get_config(snap)
        local mode = tostring(first_defined(cfg.approval_mode, '—'))
        local lines = util.header('Main Agent', inner_w, ui, {
          make_button('Refresh', 'ExBlue', function()
            refresh_main(ctx)
          end),
          make_button('Change Mode', 'ExYellow', function()
            change_mode(ctx)
          end),
        })
        local max_w = math.max(16, math.floor(inner_w * 0.5))
        local tbl = {
          { 'Field', 'Value' },
          { 'Approval Mode', { { mode, mode_hl(mode) } } },
          { 'Backend', truncate(util.format_value(first_defined(cfg.backend, snap.backend)), max_w) },
          { 'Model', truncate(util.format_value(first_defined(cfg.model, snap.model)), max_w) },
        }
        for _, l in ipairs(ui.table(tbl, inner_w, 'ExBlue')) do
          lines[#lines + 1] = l
        end
        local err = util.error_line(data)
        if err then
          lines[#lines + 1] = err
        end
        return lines
      end,
    },
    {
      name = 'schedules_header',
      lines = function()
        local list, data = get_schedules(state.snapshot)
        local lines = { { { '' } } }
        for _, l in ipairs(util.header(string.format('Schedules (%d)', #list), inner_w, ui, {
          make_button('Refresh', 'ExBlue', function()
            ctx.admin('admin/schedules_list', {})
          end),
        })) do
          lines[#lines + 1] = l
        end
        local err = util.error_line(data)
        if err then
          lines[#lines + 1] = err
        end
        return lines
      end,
    },
    {
      name = 'schedules_table',
      lines = function()
        local list = get_schedules(state.snapshot)
        if #list == 0 then
          return { { { '(no schedules)', 'CommentFg' } } }
        end
        local tbl = { { 'Label', 'Prompt', 'Next', 'Every', 'By' } }
        for _, s in ipairs(list) do
          local sid = s.id
          local spec = {
            schedule_id = sid,
            click = function() end,
          }
          tbl[#tbl + 1] = {
            { { truncate(first_defined(s.label, s.id, '—'), math.max(8, math.floor(inner_w * 0.18))), 'ExBlue', spec } },
            { { truncate(first_defined(s.prompt, '—'), math.max(10, math.floor(inner_w * 0.30))), 'Normal', spec } },
            { { util.relative_unix(s.next_fire_unix), 'ExYellow', spec } },
            { { fmt_interval(s.interval_secs), 'CommentFg', spec } },
            { { truncate(first_defined(s.created_by, '—'), 10), 'CommentFg', spec } },
          }
        end
        local lines = ui.table(tbl, inner_w, 'ExBlue')
        for i, s in ipairs(list) do
          local row_marks = lines[2 + (i * 2)]
          if row_marks then
            local spec = { schedule_id = s.id, click = function() end }
            for _, mark in ipairs(row_marks) do
              if mark[1] ~= '│ ' and mark[1] ~= '│' and mark[1] ~= '' then
                mark[2] = mark[2] or 'Normal'
                mark[3] = spec
              end
            end
          end
        end
        return lines
      end,
    },
    {
      name = 'main_hint',
      lines = function()
        return {
          { { 'm change approval mode (confirm; auto-all needs typed word) · x cancel schedule · r refresh', 'CommentFg' } },
        }
      end,
    },
  }
end

local function project_rows(snap)
  local raw = first_defined(snap.projects, util.panel(snap, 'projects').projects)
  if type(raw) ~= 'table' then
    return {}
  end
  local out = {}
  for _, p in ipairs(raw) do
    if type(p) == 'table' then
      out[#out + 1] = {
        name = tostring(first_defined(p.name, p.id, '—')),
        detail = tostring(first_defined(p.path, p.root, p.dir, p.description, '')),
      }
    else
      out[#out + 1] = { name = tostring(p), detail = '' }
    end
  end
  return out
end

function M.build_projects_sections(inner_w, state, ctx)
  local ui = ctx.ui
  if not util.admin_enabled(state.snapshot) then
    return util.admin_placeholder('Projects & Modes', inner_w, ui)
  end
  return {
    {
      name = 'projects_header',
      lines = function()
        return util.header('Projects & Modes (read-only)', inner_w, ui, {
          make_button('Refresh', 'ExBlue', function()
            ctx.admin('admin/main_config', {})
          end),
        })
      end,
    },
    {
      name = 'projects_table',
      lines = function()
        local rows = project_rows(state.snapshot)
        local tbl = { { 'Project', 'Path' } }
        if #rows == 0 then
          tbl[#tbl + 1] = { '(none)', '—' }
        else
          for _, r in ipairs(rows) do
            tbl[#tbl + 1] = {
              truncate(r.name, math.floor(inner_w * 0.35)),
              truncate(r.detail ~= '' and r.detail or '—', math.floor(inner_w * 0.5)),
            }
          end
        end
        return ui.table(tbl, inner_w, 'ExBlue')
      end,
    },
    {
      name = 'modes_table',
      lines = function()
        local cfg = get_config(state.snapshot)
        local ttl = type(cfg.compact_stale_ttl_secs) == 'table' and cfg.compact_stale_ttl_secs or {}
        local tbl = {
          { 'Setting', 'Value' },
          { 'Compact stale TTL (stored)', util.format_value(ttl.stored) },
          { 'Compact stale TTL (effective)', util.format_value(ttl.effective) },
          { 'Subagent default backend', util.format_value(cfg.subagent_default_backend) },
        }
        local lines = { { { '' } } }
        for _, l in ipairs(ui.table(tbl, inner_w, 'ExBlue')) do
          lines[#lines + 1] = l
        end
        lines[#lines + 1] = { { 'Read-only here; change via Web Admin or the /settings slash command.', 'CommentFg' } }
        return lines
      end,
    },
  }
end

--- Keymaps for the Main tab (tab 3). Projects tab has none.
M.keys = {
  m = function(ctx)
    change_mode(ctx)
  end,
  x = function(ctx, actions)
    if actions and actions.schedule_id then
      cancel_schedule(ctx, actions.schedule_id)
    end
  end,
  r = function(ctx)
    refresh_main(ctx)
  end,
}

function M.on_enter_main(ctx)
  if util.admin_enabled(ctx.state.snapshot) then
    refresh_main(ctx)
  end
end

function M.on_enter_projects(ctx)
  if util.admin_enabled(ctx.state.snapshot) then
    ctx.admin('admin/main_config', {})
  end
end

M.projects_keys = {
  r = function(ctx)
    ctx.admin('admin/main_config', {})
  end,
}

return M
