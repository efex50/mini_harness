-- Tab 7: Settings. Tab-local toggles + permission mode, followed by the
-- schema-driven editor for settings.json (`settings/get` / `settings/update`).
-- Updates are pessimistic: a row shows `…` until the bridge returns a new view.
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')
local model = safe.load('dashboard/settings_model')

local M = {}

local first_defined = util.first_defined

local PERMISSION_MODES = { 'auto-read', 'plan', 'ask', 'auto-all' }

function M.get_setting(snap, key)
  snap = safe.tbl(snap)
  local settings = safe.tbl(snap.settings)
  if key == 'thoughts' then
    return first_defined(snap.thoughts, snap.show_thoughts, settings.thoughts, settings.show_thoughts) == true
  elseif key == 'rtk' then
    return first_defined(snap.rtk, snap.rtk_condensing, settings.rtk, settings.rtk_condensing) == true
  elseif key == 'compact_native' then
    return first_defined(snap.compact_native, snap.native_compact, settings.compact_native, settings.native_compact)
      == true
  end
  return false
end

function M.get_mode(snap)
  snap = safe.tbl(snap)
  return tostring(first_defined(snap.mode, snap.permission_mode, 'auto-read'))
end

-- Editor state ----------------------------------------------------------------

--- Fresh editor state; the dashboard creates one per open.
function M.new_editor()
  return { view = nil, error = nil, loading = false, gen = 0, inflight = nil, queue = {}, help = nil }
end

local function editor(ctx)
  ctx.state.editor = ctx.state.editor or M.new_editor()
  return ctx.state.editor
end

local function warn(msg)
  vim.notify('mini-harness: ' .. msg, vim.log.levels.WARN)
end

--- (Re)load the view through `settings/get`. Late answers are ignored.
function M.load(ctx)
  local ed = editor(ctx)
  ed.gen = ed.gen + 1
  local gen = ed.gen
  ed.loading = true
  ed.inflight = nil
  ed.queue = {}
  ctx.settings_get(safe.wrap(function(err, result)
    if ctx.state.editor ~= ed or ed.gen ~= gen then
      return
    end
    ed.loading = false
    if err then
      ed.error = safe.str(safe.tbl(err).message, 'cannot load settings')
    elseif model.is_loaded(result) then
      ed.view, ed.error = result, nil
    else
      ed.error = 'unexpected settings/get answer'
    end
    ctx.rerender()
  end, 'settings load'))
end

local function send(ctx, key, value)
  local ed = editor(ctx)
  local gen = ed.gen
  ed.inflight = { key = key, value = value }
  ctx.settings_update(key, value, ed.view.rev, safe.wrap(function(err, result)
    if ctx.state.editor ~= ed or ed.gen ~= gen then
      return
    end
    ed.inflight = nil
    if err or not model.is_loaded(result) then
      local message = safe.str(safe.tbl(err).message, 'unexpected settings/update answer')
      ed.queue = {}
      warn(('%s not saved: %s'):format(key, message))
      if message:find('stale', 1, true) then
        M.load(ctx)
      end
    else
      ed.view, ed.error = result, nil
      -- One request at a time: each one needs the `rev` of the previous answer.
      local queued = table.remove(ed.queue, 1)
      if queued then
        send(ctx, queued.key, queued.value)
      end
    end
    ctx.rerender()
  end, 'settings update'))
end

--- Save `value` for `key`, queueing behind a request that is still in flight.
function M.update(ctx, key, value)
  local ed = editor(ctx)
  local row = model.find(ed.view, key)
  if not row then
    return
  end
  if row.field.read_only then
    warn(key .. ' is read-only')
    return
  end
  if not model.is_loaded(ed.view) then
    warn('settings are not loaded yet; press R to reload')
    return
  end
  if ed.inflight then
    for _, queued in ipairs(ed.queue) do
      if queued.key == key then
        queued.value = value
        ctx.rerender()
        return
      end
    end
    ed.queue[#ed.queue + 1] = { key = key, value = value }
  else
    send(ctx, key, value)
  end
  ctx.rerender()
end

-- The newest value requested for `key`, so repeated cycling keeps advancing.
local function latest_value(ed, row)
  for _, queued in ipairs(ed.queue) do
    if queued.key == row.key then
      return queued.value
    end
  end
  if ed.inflight and ed.inflight.key == row.key then
    return ed.inflight.value
  end
  return row.value
end

local function editable(ctx, key)
  local row = model.find(editor(ctx).view, key)
  if not row then
    return nil
  end
  if row.field.read_only then
    warn(key .. ' is read-only')
    return nil
  end
  return row
end

local function prompt(ctx, row)
  local ed = editor(ctx)
  local kind = model.kind_of(row.field)
  local current = latest_value(ed, row)
  vim.ui.input({
    prompt = safe.str(row.field.label, row.key) .. ': ',
    default = current ~= nil and tostring(current) or '',
  }, safe.wrap(function(input)
    if input == nil or ctx.state.editor ~= ed then
      return
    end
    local validate = kind == 'int' and model.validate_int or model.validate_str
    local ok, value = validate(row.field, input)
    if not ok then
      warn(row.key .. ' ' .. value)
      return
    end
    M.update(ctx, row.key, value)
  end, 'settings input'))
end

--- <CR>/<Space>/click on a field row.
function M.activate(ctx, key)
  local row = editable(ctx, key)
  if not row then
    return
  end
  local kind = model.kind_of(row.field)
  local current = latest_value(editor(ctx), row)
  if kind == 'bool' then
    M.update(ctx, key, current ~= true)
  elseif kind == 'enum' then
    local next_value = model.cycle_enum(row.field, current, 1)
    if next_value ~= nil then
      M.update(ctx, key, next_value)
    end
  else
    prompt(ctx, row)
  end
end

--- h/l on a row. Returns false when the row is not an enum field.
function M.cycle_at(ctx, actions, step)
  local key = actions and actions.setting_key
  local row = key and model.find(editor(ctx).view, key)
  if not row or model.kind_of(row.field) ~= 'enum' then
    return false
  end
  if editable(ctx, key) then
    local next_value = model.cycle_enum(row.field, latest_value(editor(ctx), row), step)
    if next_value ~= nil then
      M.update(ctx, key, next_value)
    end
  end
  return true
end

-- Rendering -------------------------------------------------------------------

local function status_text(ed)
  if ed.loading then
    return 'loading settings.json …', 'CommentFg'
  end
  if ed.error then
    return 'error: ' .. util.truncate(ed.error, 60) .. ' (R to retry)', 'ExRed'
  end
  if not model.is_loaded(ed.view) then
    return 'not loaded; showing defaults (R to load)', 'CommentFg'
  end
  return '⟳ = applies to the next session', 'CommentFg'
end

local function field_line(ed, row, inner_w, ctx)
  local spec = row.field
  local label_w = math.max(18, math.min(36, math.floor(inner_w * 0.5)))
  local label = util.truncate(safe.str(spec.label, row.key), label_w)
  local pad = string.rep(' ', math.max(1, label_w - vim.api.nvim_strwidth(label) + 2))
  local text = '  ' .. label .. pad .. util.truncate(model.display(spec, row.value), math.max(8, inner_w - label_w - 12))
  local pending = ed.inflight ~= nil and ed.inflight.key == row.key
  for _, queued in ipairs(ed.queue) do
    pending = pending or queued.key == row.key
  end
  if pending then
    text = text .. ' …'
  end
  if spec.applies == 'next_session' then
    text = text .. ' ⟳'
  end
  if spec.read_only then
    text = text .. ' (read-only)'
  end
  local key = row.key
  return {
    {
      (text:gsub('[\r\n]', ' ')),
      spec.read_only and 'ExInactive' or (pending and 'ExYellow' or 'Normal'),
      {
        setting_key = key,
        click = function()
          M.activate(ctx, key)
        end,
      },
    },
  }
end

--- ctx.toggle_setting(key) / ctx.select_mode(mode) are provided by volt_dashboard.lua.
function M.build_settings_sections(inner_w, state, ctx)
  local ui = ctx.ui
  return {
    {
      name = 'settings_header',
      lines = function()
        return {
          { { 'Bu Sekme / Tab-Local', 'MhDashTitle' } },
          ui.separator('─', inner_w, 'CommentFg'),
        }
      end,
    },
    {
      name = 'settings_toggles',
      lines = function()
        local items = {
          { key = 'thoughts', label = 'Show Thoughts' },
          { key = 'rtk', label = 'RTK Output Condensing' },
          { key = 'compact_native', label = 'Native Compact' },
        }
        local lines = {}
        for _, item in ipairs(items) do
          local key = item.key
          lines[#lines + 1] = {
            ui.checkbox({
              active = M.get_setting(state.snapshot, key),
              txt = item.label,
              check = '☑',
              uncheck = '☐',
              hlon = 'ExGreen',
              hloff = 'ExInactive',
              actions = {
                click = function()
                  ctx.toggle_setting(key)
                end,
              },
            }),
          }
        end
        return lines
      end,
    },
    {
      name = 'settings_mode',
      lines = function()
        local current_mode = M.get_mode(state.snapshot)
        local row = { { 'Permission Mode: ', 'MhDashTitle' } }
        for i, mode in ipairs(PERMISSION_MODES) do
          local active = (mode == current_mode)
          local m = mode
          if i > 1 then
            row[#row + 1] = { '  ' }
          end
          row[#row + 1] = {
            (active and '[● ' or '[○ ') .. m .. ']',
            active and 'MhDashButtonActive' or 'CommentFg',
            {
              click = function()
                ctx.select_mode(m)
              end,
            },
          }
        end
        return { { { '' } }, row, { { '' } } }
      end,
    },
    {
      name = 'settings_schema',
      lines = function()
        local ed = editor(ctx)
        local text, hl = status_text(ed)
        local lines = {
          { { 'settings.json', 'MhDashTitle' } },
          ui.separator('─', inner_w, 'CommentFg'),
          { { text, hl } },
        }
        for _, row in ipairs(model.build_rows(ed.view)) do
          if row.type == 'section' then
            lines[#lines + 1] = { { row.title, 'ExBlue' } }
          else
            lines[#lines + 1] = field_line(ed, row, inner_w, ctx)
          end
        end
        return lines
      end,
    },
    {
      name = 'settings_footer',
      lines = function()
        local ed = editor(ctx)
        local lines = { { { '' } } }
        if ed.help then
          lines[#lines + 1] = { { util.truncate(ed.help, inner_w), 'ExYellow' } }
        end
        lines[#lines + 1] = { { '<CR> toggle/edit · h/l cycle · i edit · r default · R reload · ? help', 'CommentFg' } }
        lines[#lines + 1] = { { '- menu · <Tab>/1-8 switch tabs · q close', 'CommentFg' } }
        return lines
      end,
    },
  }
end

M.keys = {
  i = function(ctx, actions)
    local key = actions and actions.setting_key
    local row = key and editable(ctx, key)
    if row then
      local kind = model.kind_of(row.field)
      if kind == 'int' or kind == 'str' then
        prompt(ctx, row)
      end
    end
  end,
  r = function(ctx, actions)
    local key = actions and actions.setting_key
    local row = key and editable(ctx, key)
    if row and row.field.default ~= nil then
      M.update(ctx, key, row.field.default)
    end
  end,
  R = function(ctx)
    M.load(ctx)
    ctx.rerender()
  end,
  ['?'] = function(ctx, actions)
    local ed = editor(ctx)
    local row = actions and actions.setting_key and model.find(ed.view, actions.setting_key)
    ed.help = row and (row.key .. ': ' .. safe.str(row.field.help)) or nil
    ctx.rerender()
  end,
}

function M.on_enter(ctx)
  M.load(ctx)
  ctx.rerender()
end

return M
