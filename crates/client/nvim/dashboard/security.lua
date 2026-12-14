-- Tab 6: Security & Skills (read-only summaries from whatever panels the bridge has delivered).
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')

local M = {}

local first_defined, truncate = util.first_defined, util.truncate

--- Extracts a list from `snap[name]` or `snap.panels[name]` (list, or table with a list field).
local function list_of(snap, name, field)
  local raw = first_defined(snap[name], util.panel(snap, name))
  if type(raw) ~= 'table' then
    return {}
  end
  if type(raw[field or name]) == 'table' then
    return raw[field or name]
  end
  if #raw > 0 then
    return raw
  end
  return {}
end

local function item_text(item)
  if type(item) ~= 'table' then
    return tostring(item)
  end
  local label = first_defined(item.label, item.name, item.id, item.event, item.action, item.kind, '—')
  local extra = first_defined(item.role, item.scope, item.status, item.trust, item.actor, item.ts, '')
  return extra ~= '' and (tostring(label) .. '  ' .. tostring(extra)) or tostring(label)
end

local function section(name, title, items, inner_w, ui, max_rows)
  return {
    name = name,
    lines = function()
      local lines = {
        { { string.format('%s (%d)', title, #items), 'MhDashTitle' } },
        ui.separator('─', inner_w, 'CommentFg'),
      }
      if #items == 0 then
        lines[#lines + 1] = { { '(none / no data)', 'CommentFg' } }
        return lines
      end
      for i = 1, math.min(#items, max_rows) do
        lines[#lines + 1] = { { '  ' .. truncate(item_text(items[i]), inner_w - 4), 'Normal' } }
      end
      if #items > max_rows then
        lines[#lines + 1] = { { string.format('  … %d more', #items - max_rows), 'CommentFg' } }
      end
      return lines
    end,
  }
end

function M.build_security_sections(inner_w, state, ctx)
  local ui = ctx.ui
  if not util.admin_enabled(state.snapshot) then
    return util.admin_placeholder('Security & Skills', inner_w, ui)
  end
  local snap = state.snapshot
  return {
    section('sec_tokens', 'Tokens', list_of(snap, 'tokens'), inner_w, ui, 4),
    section('sec_audit', 'Recent Audit', list_of(snap, 'audit', 'entries'), inner_w, ui, 5),
    section('sec_skills', 'Skills', list_of(snap, 'skills'), inner_w, ui, 5),
    {
      name = 'sec_hint',
      lines = function()
        return {
          { { '' } },
          { { 'Read-only summary. Secrets are never shown here; manage via the Admin API / CLI.', 'CommentFg' } },
        }
      end,
    },
  }
end

M.keys = {}

return M
