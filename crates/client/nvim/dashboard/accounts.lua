-- Tab 5: Accounts & Quotas (read-only; no account mutation is ever offered from nvim).
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')

local M = {}

local first_defined, truncate, make_button = util.first_defined, util.truncate, util.make_button

local function get_data(snap)
  local data = util.panel(snap, 'accounts')
  return util.records(data.accounts), data
end

--- Compact one-line quota summary used by the Overview tab.
function M.summary_line(snap)
  local _, data = get_data(snap)
  local summary = first_defined(data.quota_summary, snap.quota_summary)
  local level = first_defined(data.quota_level, snap.quota_level)
  return summary, level
end

local function refresh(ctx)
  ctx.admin('admin/accounts_usage', { refresh = true })
end

local function quota_lines(q, bar_w, ui)
  local pct = util.to_percent(q.remaining_pct)
  local disabled = q.disabled == true
  local hl = disabled and 'CommentFg' or util.level_hl(pct)
  local row = { { '    ' } }
  row[#row + 1] = { string.format('%-6s', truncate(first_defined(q.label, '—'), 6)), 'CommentFg' }
  if pct ~= nil and not disabled then
    local bar = ui.progressbar({
      w = bar_w,
      val = pct,
      icon = { on = '━', off = '─' },
      hl = { on = hl, off = 'CommentFg' },
    })
    row[#row + 1] = bar[1]
    row[#row + 1] = bar[2]
    row[#row + 1] = { string.format(' %3d%%', pct), hl }
  else
    row[#row + 1] = { string.rep('─', bar_w) .. '  n/a', 'CommentFg' }
  end
  local reset = first_defined(q.resets_in)
  if reset then
    row[#row + 1] = { '  reset ' .. tostring(reset), 'CommentFg' }
  end
  local lines = { row }
  -- Provider detail (e.g. DeepSeek balance) goes on its own line.
  if q.detail ~= nil and q.detail ~= '' then
    lines[#lines + 1] = { { '      ' .. truncate(q.detail, 60), 'ExBlue' } }
  end
  return lines
end

function M.build_accounts_sections(inner_w, state, ctx)
  local ui = ctx.ui
  if not util.admin_enabled(state.snapshot) then
    return util.admin_placeholder('Accounts & Quotas', inner_w, ui)
  end
  return {
    {
      name = 'accounts_header',
      lines = function()
        local list, data = get_data(state.snapshot)
        local lines = util.header(string.format('Accounts & Quotas (%d)', #list), inner_w, ui, {
          make_button('Refresh', 'ExBlue', function()
            refresh(ctx)
          end),
        })
        local summary, level = M.summary_line(state.snapshot)
        if summary and summary ~= '' then
          lines[#lines + 1] = {
            { 'Summary: ', 'CommentFg' },
            { tostring(summary), util.quota_level_hl(level) },
          }
        end
        local err = util.error_line(data)
        if err then
          lines[#lines + 1] = err
        end
        return lines
      end,
    },
    {
      name = 'accounts_list',
      lines = function()
        local list = get_data(state.snapshot)
        if #list == 0 then
          return { { { '(no accounts)', 'CommentFg' } } }
        end
        local bar_w = math.max(10, math.min(28, inner_w - 40))
        local lines = {}
        for _, a in ipairs(list) do
          local enabled = a.enabled ~= false
          local head = {
            { enabled and '● ' or '○ ', enabled and 'ExGreen' or 'ExInactive' },
            { truncate(first_defined(a.name, '—'), 18), enabled and 'ExBlue' or 'ExInactive' },
            { '  ' .. tostring(first_defined(a.provider_label, a.backend, '')), 'CommentFg' },
          }
          if a.priority ~= nil then
            head[#head + 1] = { '  #' .. tostring(a.priority), 'ExYellow' }
          end
          local tags = util.tags_text(a.tags)
          if tags ~= '—' then
            head[#head + 1] = { '  [' .. truncate(tags, 24) .. ']', 'CommentFg' }
          end
          if a.cooldown_until ~= nil and tonumber(a.cooldown_until) and tonumber(a.cooldown_until) > os.time() then
            head[#head + 1] = { '  cooldown ' .. util.relative_unix(a.cooldown_until), 'ExRed' }
          end
          lines[#lines + 1] = head
          local quotas = util.records(a.quotas)
          if #quotas == 0 then
            lines[#lines + 1] = { { '    (no quota data)', 'CommentFg' } }
          end
          for _, q in ipairs(quotas) do
            for _, l in ipairs(quota_lines(q, bar_w, ui)) do
              lines[#lines + 1] = l
            end
          end
        end
        return lines
      end,
    },
    {
      name = 'accounts_hint',
      lines = function()
        return {
          { { '' } },
          { { 'r refresh quotas · Accounts are managed by humans only:', 'CommentFg' } },
          { { '  CLI: mini_harness account … · Telegram admin DM · Web Admin (step-up)', 'CommentFg' } },
        }
      end,
    },
  }
end

M.keys = {
  r = function(ctx)
    refresh(ctx)
  end,
}

function M.on_enter(ctx)
  if util.admin_enabled(ctx.state.snapshot) then
    ctx.admin('admin/accounts_usage', {})
  end
end

return M
