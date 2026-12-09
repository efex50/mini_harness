-- Tab 7: Settings (runtime toggles + permission mode; moved from the old Settings tab).
local util = dofile((debug.getinfo(1, 'S').source:sub(2):gsub('[^/]+$', '')) .. 'util.lua')

local M = {}

local first_defined = util.first_defined

local PERMISSION_MODES = { 'auto-read', 'plan', 'ask', 'auto-all' }

function M.get_setting(snap, key)
  local settings = type(snap.settings) == 'table' and snap.settings or {}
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
  return tostring(first_defined(snap.mode, snap.permission_mode, 'auto-read'))
end

--- ctx.toggle_setting(key) / ctx.select_mode(mode) are provided by volt_dashboard.lua.
function M.build_settings_sections(inner_w, state, ctx)
  local ui = ctx.ui
  return {
    {
      name = 'settings_header',
      lines = function()
        return {
          { { 'Runtime Toggles', 'MhDashTitle' } },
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
        return {
          { { '' } },
          ui.separator('─', inner_w, 'CommentFg'),
          row,
          { { '' } },
          { { 'Tip: <CR>/<Space>/Click to toggle · h/l to select mode · <Tab>/1-7 switch tabs · q close', 'CommentFg' } },
        }
      end,
    },
  }
end

M.keys = {}

return M
