-- Mini-Elm UI chrome store with 16ms frame coalescer and automatic spinner.
local M = {}

local uv = vim.uv or vim.loop
local FRAMES = { '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏' }

local function fresh_dirty()
  return { winbar = false, tabline = false, statusline = false, activity = {} }
end

local function fresh_state()
  return {
    tabs = {},
    log_stats = { error = 0, warn = 0, total = 0, ring_len = 0 },
    workers_count = 0,
    spinner_idx = 1,
    dirty = fresh_dirty(),
  }
end

local state = fresh_state()
local on_activity = nil
local get_current_tab = function() return vim.api.nvim_get_current_tabpage() end
local flush_timer, spinner_timer = nil, nil

local function stop_timer(timer)
  if timer then
    pcall(timer.stop, timer)
    pcall(timer.close, timer)
  end
  return nil
end

local function tab_active(info)
  return type(info) == 'table' and (info.busy == true or info.connecting == true)
end

local function has_dirty()
  local d = state.dirty
  return d.winbar or d.tabline or d.statusline or next(d.activity) ~= nil
end

local function mark_dirty(winbar, tabline, statusline, activity_tab)
  local d = state.dirty
  if winbar then d.winbar = true end
  if tabline then d.tabline = true end
  if statusline then d.statusline = true end
  if activity_tab ~= nil then d.activity[activity_tab] = true end
end

local function sync_spinner()
  if not M.any_active() then
    spinner_timer = stop_timer(spinner_timer)
    return
  end
  if spinner_timer then return end
  state.spinner_idx = 1
  local timer = uv.new_timer()
  if not timer then return end
  spinner_timer = timer
  timer:start(120, 120, vim.schedule_wrap(function()
    if spinner_timer ~= timer then return end
    if not M.any_active() then
      spinner_timer = stop_timer(spinner_timer)
      return
    end
    M.dispatch({ type = 'spinner_tick' })
  end))
end

function M.setup(opts)
  opts = opts or {}
  if opts.on_activity ~= nil then on_activity = opts.on_activity end
  if opts.current_tab ~= nil then get_current_tab = opts.current_tab end
end

function M.stop()
  flush_timer = stop_timer(flush_timer)
  spinner_timer = stop_timer(spinner_timer)
end

function M.reset()
  M.stop()
  state = fresh_state()
end

function M.get() return state end
function M.tab(tab) return state.tabs[tab] end
function M.is_active(tab) return tab_active(state.tabs[tab]) end
function M.is_spinning() return spinner_timer ~= nil end
function M.spinner_frame() return FRAMES[state.spinner_idx] or FRAMES[1] end

function M.any_active()
  for _, info in pairs(state.tabs) do
    if tab_active(info) then return true end
  end
  return false
end

function M.elapsed(tab)
  local info = state.tabs[tab]
  return (info and info.started_at) and math.max(0, uv.hrtime() - info.started_at) / 1e9 or 0
end

function M.phase(tab)
  local info = state.tabs[tab] or {}
  if info.connecting == true then return 'connecting' end
  if info.streaming == true then return 'streaming' end
  return 'thinking'
end

function M.activity_text(tab)
  if not M.is_active(tab) then return nil end
  local info = state.tabs[tab] or {}
  local label = info.tool_label or M.phase(tab)
  local text = ('%s %s (%.1fs)…'):format(M.spinner_frame(), label, M.elapsed(tab))
  if info.plan_summary then
    text = text .. '  ·  plan: ' .. info.plan_summary
  end
  return text
end

function M.flush_now()
  flush_timer = stop_timer(flush_timer)
  if not has_dirty() then return false end
  local ok_mode, mode = pcall(vim.api.nvim_get_mode)
  if ok_mode and type(mode) == 'table' and mode.blocking then
    M.flush()
    return false
  end
  local d = state.dirty
  state.dirty = fresh_dirty()
  if on_activity then
    for tab, flagged in pairs(d.activity) do
      if flagged then pcall(on_activity, tab, M.activity_text(tab)) end
    end
  end
  if d.winbar or d.tabline or d.statusline then
    if type(vim.api.nvim__redraw) == 'function' then
      pcall(vim.api.nvim__redraw, { winbar = d.winbar, tabline = d.tabline, statusline = d.statusline })
    else
      pcall(vim.cmd, 'redrawstatus! | redrawtabline')
    end
  end
  return true
end

function M.flush()
  if flush_timer or not has_dirty() then return end
  local timer = uv.new_timer()
  if not timer then
    vim.schedule(M.flush_now)
    return
  end
  flush_timer = timer
  timer:start(16, 0, vim.schedule_wrap(function()
    if flush_timer == timer then flush_timer = nil end
    stop_timer(timer)
    M.flush_now()
  end))
end

local reducers = {
  tab_status = function(msg)
    local prev = state.tabs[msg.tab] or {}
    local was_active = tab_active(prev)
    local status = type(msg.status) == 'table' and msg.status or {}
    for k, v in pairs(status) do prev[k] = v end
    if status.permission_mode ~= nil and status.mode == nil then prev.mode = status.permission_mode end
    if (status.token_count ~= nil or status.usage ~= nil) and status.tokens == nil then
      prev.tokens = status.token_count or status.usage
    end
    local now_active = tab_active(prev)
    if now_active and not was_active then
      prev.started_at = prev.started_at or uv.hrtime()
    elseif not now_active then
      prev.started_at, prev.streaming, prev.tool_label, prev.plan_summary = nil, false, nil, nil
    end
    state.tabs[msg.tab] = prev
    mark_dirty(true, true, true, msg.tab)
  end,

  tab_optimistic_busy = function(msg)
    local info = state.tabs[msg.tab] or {}
    info.busy, info.streaming, info.started_at = true, false, uv.hrtime()
    state.tabs[msg.tab] = info
    mark_dirty(true, true, true, msg.tab)
  end,

  tab_streaming = function(msg)
    local info = state.tabs[msg.tab] or {}
    local streaming = msg.streaming ~= false
    info.streaming = streaming
    if streaming and msg.tab ~= get_current_tab() then info.unread = true end
    state.tabs[msg.tab] = info
    mark_dirty(true, true, false, msg.tab)
  end,

  tab_activity = function(msg)
    local info = state.tabs[msg.tab] or {}
    local next_tool = (type(msg.tool) == 'string' and msg.tool ~= '') and msg.tool or nil
    local next_plan = (type(msg.plan) == 'string' and msg.plan ~= '') and msg.plan or nil
    if msg.tool == nil and msg.has_tool ~= true then
      next_tool = info.tool_label
    end
    if msg.plan == nil and msg.has_plan ~= true then
      next_plan = info.plan_summary
    end
    if info.tool_label == next_tool and info.plan_summary == next_plan then
      return
    end
    info.tool_label = next_tool
    info.plan_summary = next_plan
    state.tabs[msg.tab] = info
    mark_dirty(false, false, false, msg.tab)
  end,

  tab_focus = function(msg)
    if state.tabs[msg.tab] then state.tabs[msg.tab].unread = false end
    mark_dirty(true, true, false)
  end,

  tab_close = function(msg)
    state.tabs[msg.tab] = nil
    state.dirty.activity[msg.tab] = nil
    mark_dirty(false, true, false)
  end,

  log_stats = function(msg)
    for _, f in ipairs({ 'error', 'warn', 'total', 'ring_len' }) do
      if type(msg[f]) == 'number' then state.log_stats[f] = msg[f] end
    end
    mark_dirty(false, false, true)
  end,

  workers_count = function(msg)
    state.workers_count = tonumber(msg.count) or 0
    mark_dirty(false, false, true)
  end,

  spinner_tick = function()
    state.spinner_idx = (state.spinner_idx % #FRAMES) + 1
    mark_dirty(true, true, false)
    for tab, info in pairs(state.tabs) do
      if tab_active(info) then state.dirty.activity[tab] = true end
    end
  end,
}

function M.dispatch(msg)
  if type(msg) ~= 'table' then return end
  local fn = reducers[msg.type]
  if not fn or (msg.type:sub(1, 4) == 'tab_' and msg.tab == nil) then return end
  fn(msg)
  sync_spinner()
  M.flush()
end

return M
