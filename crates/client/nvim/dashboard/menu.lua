-- Tab 1: Ana Menü, the hub of the dashboard. `-` / <BS> returns here from any tab.
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')

local M = {}

--- `action` is `{ tab = <alias> }` or `{ open = <dashboard opts callback> }`.
M.ITEMS = {
  { key = 'o', label = 'Overview', desc = 'Oturum, bağlam ve log özeti', action = { tab = 'overview' } },
  { key = 'f', label = 'Fleet & Pairing', desc = 'Worker listesi ve eşleştirme', action = { tab = 'fleet' } },
  { key = 'm', label = 'Main & Schedules', desc = 'Ana ajan ve zamanlamalar', action = { tab = 'main' } },
  { key = 'p', label = 'Projects & Modes', desc = 'Projeler ve modlar', action = { tab = 'projects' } },
  { key = 'a', label = 'Accounts & Quotas', desc = 'Hesaplar ve kota', action = { tab = 'accounts' } },
  { key = 'x', label = 'Security & Skills', desc = 'Token, audit, skill', action = { tab = 'security' } },
  { key = 's', label = 'Ayarlar', desc = 'Settings', action = { tab = 'settings' } },
  { key = 'M', label = 'Model & Account Picker', desc = '<Space>m', action = { open = 'on_model' } },
  { key = 'h', label = 'Sessions', desc = '<Space>h', action = { open = 'on_sessions' } },
  { key = 'c', label = 'Command Palette', desc = '<Space>c', action = { open = 'on_palette' } },
}

--- Lines of the status header, from the dashboard snapshot.
function M.status_lines(snap)
  snap = safe.tbl(snap)
  local account = util.first_defined(snap.account)
  if account == 'auto' and util.first_defined(snap.account_active) then
    account = ('auto(%s)'):format(tostring(snap.account_active))
  end
  local workers = util.first_defined(snap.workers_list, snap.fleet_workers, snap.workers, snap.workers_count)
  local count = type(workers) == 'table' and #workers or (tonumber(workers) or 0)
  local fleet = 'no admin'
  if util.admin_enabled(snap) then
    fleet = (count > 0 and '● ' or '○ ') .. count .. ' worker'
  end
  return {
    ('backend: %s · model: %s'):format(
      util.format_value(util.first_defined(snap.backend, snap.target, snap.provider)),
      util.format_value(snap.model)
    ),
    ('hesap: %s · fleet: %s · onay: %s'):format(
      util.format_value(account),
      fleet,
      tostring(util.first_defined(snap.mode, snap.permission_mode, 'auto-read'))
    ),
  }
end

function M.build_menu_sections(inner_w, state, ctx)
  local ui = ctx.ui
  return {
    {
      name = 'menu_status',
      lines = function()
        local lines = { { { 'mini_harness — Ana Menü', 'MhDashTitle' } } }
        for _, text in ipairs(M.status_lines(state.snapshot)) do
          lines[#lines + 1] = { { util.truncate((text:gsub('[\r\n]', ' ')), inner_w), 'CommentFg' } }
        end
        lines[#lines + 1] = ui.separator('─', inner_w, 'CommentFg')
        return lines
      end,
    },
    {
      name = 'menu_items',
      lines = function()
        local lines = {}
        for _, item in ipairs(M.ITEMS) do
          local text = ('[%s] %-24s %s'):format(item.key, item.label, item.desc)
          lines[#lines + 1] = {
            {
              util.truncate(text, inner_w),
              'MhDashButton',
              {
                click = function()
                  ctx.run_menu_action(item.action)
                end,
              },
            },
          }
        end
        lines[#lines + 1] = { { '' } }
        lines[#lines + 1] = { { 'j/k + <CR> or the bracketed key · - back to menu · q close', 'CommentFg' } }
        return lines
      end,
    },
  }
end

M.keys = {}
for _, item in ipairs(M.ITEMS) do
  M.keys[item.key] = function(ctx)
    ctx.run_menu_action(item.action)
  end
end

return M
