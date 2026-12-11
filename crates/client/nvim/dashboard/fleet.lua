-- Tab 2: Fleet & Pairing (workers + pending device pairings).
local dashboard_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(vim.fs.dirname(dashboard_dir) .. '/safe.lua')
package.loaded['mh.safe'] = safe

local util = safe.load('dashboard/util')

local M = {}

local first_defined, truncate, make_button, invoke_cb =
  util.first_defined, util.truncate, util.make_button, util.invoke_cb

function M.get_workers(snap)
  local raw = first_defined(snap.workers_list, snap.fleet_workers, snap.workers)
  if type(raw) ~= 'table' then
    return {}
  end
  local out = {}
  for i, item in ipairs(raw) do
    if type(item) == 'table' then
      local load = item.load
      if type(load) == 'number' then
        load = string.format('%.2f', load)
      elseif load == nil or load == '' then
        load = '—'
      else
        load = tostring(load)
      end
      out[#out + 1] = {
        id = tostring(first_defined(item.id, item.name, 'worker-' .. i)),
        status = tostring(first_defined(item.status, item.state, 'unknown')),
        tags = util.tags_text(item.tags),
        load = load,
      }
    else
      out[#out + 1] = { id = tostring(item), status = 'unknown', tags = '—', load = '—' }
    end
  end
  return out
end

local function worker_status_hl(status)
  local s = tostring(status or ''):lower()
  if s == 'ready' or s == 'idle' or s == 'online' or s == 'connected' or s == 'ok' then
    return 'ExGreen'
  elseif s == 'busy' or s == 'running' or s == 'working' or s == 'warming' or s == 'pending' or s == 'draining' then
    return 'ExYellow'
  elseif s == 'error' or s == 'failed' or s == 'offline' or s == 'dead' or s == 'disconnected' then
    return 'ExRed'
  end
  return 'CommentFg'
end

local function get_pairings(snap)
  local data = util.panel(snap, 'pairings')
  return util.records(data.pairings), data
end

local function find_pairing(snap, id)
  for _, p in ipairs((get_pairings(snap))) do
    if tostring(p.id) == tostring(id) then
      return p
    end
  end
  return nil
end

--- Approve: pair code via inputsecret (never echoed/stored), then explicit confirm.
local function approve_pairing(ctx, id)
  local p = find_pairing(ctx.state.snapshot, id)
  if not p then
    return
  end
  local pair_code = vim.fn.inputsecret('Pair code: ')
  if type(pair_code) ~= 'string' or pair_code == '' then
    vim.notify('mini-harness: pairing approve cancelled', vim.log.levels.INFO)
    return
  end
  local msg = string.format(
    'Approve pairing for "%s" (%s)?\nFingerprint: %s',
    tostring(first_defined(p.worker_name, p.hostname, p.id)),
    tostring(first_defined(p.peer, '?')),
    tostring(first_defined(p.fingerprint, '?'))
  )
  if util.confirm(msg) then
    ctx.admin('admin/pairing_approve', {
      id = p.id,
      pair_code = pair_code,
      expected_fingerprint = p.fingerprint,
    })
  end
  pair_code = nil -- luacheck: ignore
end

local function deny_pairing(ctx, id)
  local p = find_pairing(ctx.state.snapshot, id)
  if not p then
    return
  end
  local msg = string.format('Deny pairing for "%s"?', tostring(first_defined(p.worker_name, p.hostname, p.id)))
  if util.confirm(msg) then
    ctx.admin('admin/pairing_deny', { id = p.id })
  end
end

local function refresh(ctx)
  invoke_cb(ctx.state.opts.on_refresh_workers)
  ctx.admin('admin/pairings_list', {})
end

local function make_row_clickable(lines, line_idx, spec)
  local row_marks = lines[line_idx]
  if not row_marks then
    return
  end
  for _, mark in ipairs(row_marks) do
    if mark[1] ~= '│ ' and mark[1] ~= '│' and mark[1] ~= '' then
      mark[2] = mark[2] or 'Normal'
      mark[3] = spec
    end
  end
end

function M.build_fleet_sections(inner_w, state, ctx)
  local ui = ctx.ui
  local sections = {
    {
      name = 'workers_toolbar',
      lines = function()
        local workers = M.get_workers(state.snapshot)
        return {
          {
            { string.format('Connected Fleet Workers (%d)  ', #workers), 'MhDashTitle' },
            make_button('Refresh', 'ExBlue', function()
              refresh(ctx)
            end),
          },
        }
      end,
    },
    {
      name = 'workers_table',
      lines = function()
        local workers = M.get_workers(state.snapshot)
        local tbl = { { 'ID', 'Status', 'Tags', 'Load' } }
        if #workers == 0 then
          tbl[#tbl + 1] = { '(none)', '—', '—', '—' }
        else
          for _, w in ipairs(workers) do
            local wid = w.id
            local spec = {
              worker_id = wid,
              click = function()
                invoke_cb(state.opts.on_worker_shell, wid)
              end,
            }
            tbl[#tbl + 1] = {
              { { truncate(wid, math.max(10, math.floor(inner_w * 0.25))), 'ExBlue', spec } },
              { { w.status, worker_status_hl(w.status), spec } },
              { { truncate(w.tags, math.max(10, math.floor(inner_w * 0.30))), 'Normal', spec } },
              { { w.load, 'CommentFg', spec } },
            }
          end
        end
        local lines = ui.table(tbl, inner_w, 'ExBlue')
        for wi, w in ipairs(workers) do
          local wid = w.id
          make_row_clickable(lines, 2 + (wi * 2), {
            worker_id = wid,
            click = function()
              invoke_cb(state.opts.on_worker_shell, wid)
            end,
          })
        end
        return lines
      end,
    },
    {
      name = 'workers_hint',
      lines = function()
        return {
          { { '<CR> shell · a approve · x reject · R restart · S shutdown · U update · r refresh', 'CommentFg' } },
        }
      end,
    },
  }

  if not util.admin_enabled(state.snapshot) then
    local ph = util.admin_placeholder('Pending Pairings', inner_w, ui)
    sections[#sections + 1] = ph[1]
    return sections
  end

  sections[#sections + 1] = {
    name = 'pairings_header',
    lines = function()
      local list, data = get_pairings(state.snapshot)
      local lines = { { { '' } } }
      for _, l in ipairs(util.header(string.format('Pending Pairings (%d)', #list), inner_w, ui, {
        make_button('Refresh', 'ExBlue', function()
          ctx.admin('admin/pairings_list', {})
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
  }
  sections[#sections + 1] = {
    name = 'pairings_table',
    lines = function()
      local list = get_pairings(state.snapshot)
      if #list == 0 then
        return { { { '(no pending pairings)', 'CommentFg' } } }
      end
      local tbl = { { 'Worker', 'Host', 'Fingerprint', 'Code', 'Expires' } }
      for _, p in ipairs(list) do
        local pid = p.id
        local spec = {
          pairing_id = pid,
          click = function()
            approve_pairing(ctx, pid)
          end,
        }
        tbl[#tbl + 1] = {
          { { truncate(first_defined(p.worker_name, '—'), math.max(8, math.floor(inner_w * 0.18))), 'ExBlue', spec } },
          { { truncate(first_defined(p.hostname, '—'), math.max(8, math.floor(inner_w * 0.18))), 'Normal', spec } },
          { { truncate(first_defined(p.fingerprint, '—'), math.max(10, math.floor(inner_w * 0.28))), 'CommentFg', spec } },
          { { tostring(first_defined(p.pair_code_hint, '—')), 'ExYellow', spec } },
          { { util.relative_unix(p.expires_at), 'CommentFg', spec } },
        }
      end
      local lines = ui.table(tbl, inner_w, 'ExBlue')
      for i, p in ipairs(list) do
        local pid = p.id
        make_row_clickable(lines, 2 + (i * 2), {
          pairing_id = pid,
          click = function()
            approve_pairing(ctx, pid)
          end,
        })
      end
      return lines
    end,
  }
  sections[#sections + 1] = {
    name = 'pairings_hint',
    lines = function()
      return {
        { { 'On a pairing row: a approve (asks pair code, hidden) · d deny · both need confirmation', 'CommentFg' } },
      }
    end,
  }
  return sections
end

--- Keymaps handled while this tab is active. `actions` = clickable action table at the cursor row.
M.keys = {
  r = function(ctx)
    refresh(ctx)
  end,
  a = function(ctx, actions)
    if actions and actions.pairing_id then
      approve_pairing(ctx, actions.pairing_id)
    elseif actions and actions.worker_id then
      invoke_cb(ctx.state.opts.on_worker_control, actions.worker_id, 'approve')
    end
  end,
  d = function(ctx, actions)
    if actions and actions.pairing_id then
      deny_pairing(ctx, actions.pairing_id)
    end
  end,
  x = function(ctx, actions)
    if actions and actions.worker_id then
      invoke_cb(ctx.state.opts.on_worker_control, actions.worker_id, 'reject')
    end
  end,
  R = function(ctx, actions)
    if actions and actions.worker_id then
      invoke_cb(ctx.state.opts.on_worker_control, actions.worker_id, 'restart')
    end
  end,
  S = function(ctx, actions)
    if actions and actions.worker_id then
      invoke_cb(ctx.state.opts.on_worker_control, actions.worker_id, 'shutdown')
    end
  end,
  U = function(ctx, actions)
    if actions and actions.worker_id then
      invoke_cb(ctx.state.opts.on_worker_control, actions.worker_id, 'update')
    end
  end,
}

--- RPCs to (re)load when the tab becomes active.
function M.on_enter(ctx)
  if util.admin_enabled(ctx.state.snapshot) then
    ctx.admin('admin/pairings_list', {})
  end
end

return M
