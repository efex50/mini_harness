-- Process-less asciinema (.cast) player + one-line HUD for the Neovim UI.
--
-- Rust owns decoding/seek/keyframes; this module only feeds already-sanitized
-- bytes to nvim_open_term and renders the floating transport bar.
local M = {}

local players = {}
local last_player = nil
local next_id = 0
local config = { on_action = nil, on_close = nil }

local B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'
local B64_MAP = {}
for i = 1, #B64 do
  B64_MAP[B64:sub(i, i)] = i - 1
end

function M.base64_decode(data)
  if type(data) ~= 'string' then
    return ''
  end
  data = data:gsub('%s', ''):gsub('-', '+'):gsub('_', '/')
  local out = {}
  for i = 1, #data, 4 do
    local c1, c2 = data:sub(i, i), data:sub(i + 1, i + 1)
    local c3, c4 = data:sub(i + 2, i + 2), data:sub(i + 3, i + 3)
    local n1, n2 = B64_MAP[c1], B64_MAP[c2]
    if not n1 or not n2 then
      break
    end
    local n3 = B64_MAP[c3] or 0
    local n4 = B64_MAP[c4] or 0
    local n = n1 * 262144 + n2 * 4096 + n3 * 64 + n4
    out[#out + 1] = string.char(math.floor(n / 65536) % 256)
    if c3 ~= '=' and c3 ~= '' then
      out[#out + 1] = string.char(math.floor(n / 256) % 256)
    end
    if c4 ~= '=' and c4 ~= '' then
      out[#out + 1] = string.char(n % 256)
    end
  end
  return table.concat(out)
end

function M.format_time(seconds)
  seconds = math.max(0, math.floor(tonumber(seconds) or 0))
  local hours = math.floor(seconds / 3600)
  local minutes = math.floor((seconds % 3600) / 60)
  local secs = seconds % 60
  if hours > 0 then
    return ('%d:%02d:%02d'):format(hours, minutes, secs)
  end
  return ('%02d:%02d'):format(minutes, secs)
end

function M.format_hud(st)
  local position = tonumber(st.position) or 0
  local duration = tonumber(st.duration) or 0
  local speed = tonumber(st.speed) or 1
  local percent = 0
  if duration > 0 then
    percent = math.floor(position / duration * 100 + 0.5)
  end
  local speed_text
  if math.abs(speed - math.floor(speed)) < 0.001 then
    speed_text = ('%.1fx'):format(speed)
  else
    speed_text = ('%.2fx'):format(speed)
  end
  local marker = ''
  if st.marker_index and st.markers and st.markers[st.marker_index] then
    marker = ' · m' .. tostring(st.marker_index)
  end
  return ('%s %s/%s · %s · %d%%%s'):format(
    st.paused and '⏸' or '▶',
    M.format_time(position),
    M.format_time(duration),
    speed_text,
    percent,
    marker
  )
end

local function resolve(params, st)
  if st then
    return st
  end
  if params and params.id and players[params.id] then
    return players[params.id]
  end
  if params and params.cast_id and players[params.cast_id] then
    return players[params.cast_id]
  end
  return last_player
end

local function set_lines(buf, text)
  vim.bo[buf].modifiable = true
  local lines = {}
  for line in ((text or '') .. '\n'):gmatch('(.-)\n') do
    lines[#lines + 1] = line
  end
  if #lines == 0 then
    lines = { '' }
  end
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
end

function M.render_hud(st)
  if not st or st.closed or not st.hud_buf or not vim.api.nvim_buf_is_valid(st.hud_buf) then
    return
  end
  set_lines(st.hud_buf, M.format_hud(st))
  pcall(vim.api.nvim_win_set_cursor, st.hud_win, { 1, 0 })
end

local function emit(st, name, value)
  if st.on_action then
    pcall(st.on_action, name, value, st)
  end
  if config.on_action then
    pcall(config.on_action, name, value, st)
  end
end

function M.open(params)
  params = params or {}
  next_id = next_id + 1
  local id = params.id or next_id
  local columns, lines = vim.o.columns, vim.o.lines
  local width = math.max(20, math.min(columns - 4, params.width or math.floor(columns * 0.8)))
  local height = math.max(6, math.min(lines - 4, params.height or math.floor(lines * 0.6)))
  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].modeline = false
  pcall(vim.api.nvim_buf_set_name, buf, ('mh://cast/%d'):format(next_id))

  local chan
  local ok, result = pcall(vim.api.nvim_open_term, buf, { on_input = function() end })
  if ok then
    chan = result
  end

  local win
  if params.tab then
    vim.cmd('tabnew')
    win = vim.api.nvim_get_current_win()
    vim.api.nvim_win_set_buf(win, buf)
  else
    win = vim.api.nvim_open_win(buf, true, {
      relative = 'editor',
      style = 'minimal',
      border = 'rounded',
      title = ' cast ',
      title_pos = 'center',
      width = width,
      height = height,
      row = math.max(1, math.floor((lines - height) / 2) - 1),
      col = math.max(1, math.floor((columns - width) / 2) - 1),
    })
  end

  local hud_buf = vim.api.nvim_create_buf(false, true)
  vim.bo[hud_buf].buftype = 'nofile'
  vim.bo[hud_buf].bufhidden = 'wipe'
  vim.bo[hud_buf].swapfile = false
  vim.bo[hud_buf].modeline = false
  vim.bo[hud_buf].filetype = 'mh_cast_hud'
  local hud_win = vim.api.nvim_open_win(hud_buf, false, {
    relative = 'editor',
    anchor = 'SW',
    style = 'minimal',
    border = 'rounded',
    width = width,
    height = 1,
    row = math.max(2, lines - 2),
    col = math.max(1, math.floor((columns - width) / 2) - 1),
  })

  local st = {
    id = id,
    buf = buf,
    chan = chan,
    win = win,
    hud_buf = hud_buf,
    hud_win = hud_win,
    paused = false,
    position = params.position or 0,
    duration = params.duration or 0,
    speed = params.speed or 1,
    markers = params.markers or {},
    marker_index = nil,
    frames = 0,
    closed = false,
    on_action = params.on_action,
    on_close = params.on_close,
  }
  players[st.id] = st
  last_player = st

  local function map(lhs, fn, desc)
    vim.keymap.set('n', lhs, function()
      if not st.closed then
        fn()
      end
    end, { buffer = buf, silent = true, nowait = true, desc = desc })
  end
  map('<Space>', function()
    M.toggle_pause(st)
  end, 'pause/resume')
  map('<Left>', function()
    M.seek(st, -5)
  end, 'seek -5s')
  map('<Right>', function()
    M.seek(st, 5)
  end, 'seek +5s')
  map('<S-Left>', function()
    M.seek(st, -30)
  end, 'seek -30s')
  map('<S-Right>', function()
    M.seek(st, 30)
  end, 'seek +30s')
  map('<', function()
    M.speed(st, -1)
  end, 'slower')
  map('>', function()
    M.speed(st, 1)
  end, 'faster')
  for digit = 0, 9 do
    map(tostring(digit), function()
      M.seek_percent(st, digit * 10)
    end, ('seek %d%%'):format(digit * 10))
  end
  map(']m', function()
    M.marker(st, 1)
  end, 'next marker')
  map('[m', function()
    M.marker(st, -1)
  end, 'previous marker')
  map('q', function()
    M.close(st)
  end, 'quit playback')

  M.render_hud(st)
  return st
end

function M.on_frame(params, st)
  st = resolve(params, st)
  if not st or st.closed then
    return false
  end
  params = params or {}
  local data = params.data or params.bytes or params.frame or params.b64
  if data then
    local bytes = M.base64_decode(data)
    if st.chan then
      pcall(vim.api.nvim_chan_send, st.chan, bytes)
    end
    st.frames = st.frames + 1
  end
  if params.position ~= nil then
    st.position = params.position
  end
  if params.duration ~= nil then
    st.duration = params.duration
  end
  M.render_hud(st)
  return true
end

function M.on_hud(params, st)
  st = resolve(params, st)
  if not st or st.closed then
    return false
  end
  params = params or {}
  if params.position ~= nil then
    st.position = params.position
  end
  if params.duration ~= nil then
    st.duration = params.duration
  end
  if params.paused ~= nil then
    st.paused = params.paused
  end
  if params.speed ~= nil then
    st.speed = params.speed
  end
  if params.markers ~= nil then
    st.markers = params.markers
  end
  if params.marker_index ~= nil then
    st.marker_index = params.marker_index
  end
  M.render_hud(st)
  return true
end

function M.toggle_pause(st)
  st = resolve(nil, st)
  if not st then
    return
  end
  st.paused = not st.paused
  emit(st, 'pause', st.paused)
  M.render_hud(st)
  return st.paused
end

function M.seek(st, delta)
  st = resolve(nil, st)
  if not st then
    return
  end
  local position = (st.position or 0) + delta
  if position < 0 then
    position = 0
  end
  if st.duration and st.duration > 0 and position > st.duration then
    position = st.duration
  end
  st.position = position
  emit(st, 'seek', position)
  M.render_hud(st)
  return position
end

function M.seek_percent(st, percent)
  st = resolve(nil, st)
  if not st then
    return
  end
  percent = math.max(0, math.min(100, tonumber(percent) or 0))
  st.position = (st.duration or 0) * percent / 100
  emit(st, 'seek', st.position)
  M.render_hud(st)
  return st.position
end

function M.speed(st, direction)
  st = resolve(nil, st)
  if not st then
    return
  end
  local speed = (st.speed or 1) + (direction or 1) * 0.25
  st.speed = math.max(0.25, math.min(8, speed))
  emit(st, 'speed', st.speed)
  M.render_hud(st)
  return st.speed
end

local function marker_time(marker)
  if type(marker) == 'table' then
    return marker.time or marker.position or marker.seconds or 0
  end
  return tonumber(marker) or 0
end

function M.marker(st, direction)
  st = resolve(nil, st)
  if not st or not st.markers or #st.markers == 0 then
    return nil
  end
  local index = st.marker_index or (direction >= 0 and 0 or (#st.markers + 1))
  index = index + direction
  if index < 1 then
    index = 1
  elseif index > #st.markers then
    index = #st.markers
  end
  st.marker_index = index
  st.position = marker_time(st.markers[index])
  emit(st, 'marker', { index = index, position = st.position })
  M.render_hud(st)
  return index
end

function M.close(st)
  st = resolve(nil, st)
  if not st or st.closed then
    return false
  end
  st.closed = true
  if st.chan then
    pcall(vim.fn.chanclose, st.chan)
  end
  for _, win in ipairs({ st.hud_win, st.win }) do
    if win and vim.api.nvim_win_is_valid(win) then
      pcall(vim.api.nvim_win_close, win, true)
    end
  end
  for _, buf in ipairs({ st.hud_buf, st.buf }) do
    if buf and vim.api.nvim_buf_is_valid(buf) then
      pcall(vim.api.nvim_buf_delete, buf, { force = true })
    end
  end
  players[st.id] = nil
  if last_player == st then
    last_player = nil
  end
  local on_close = st.on_close or config.on_close
  if on_close then
    pcall(on_close, st.id, st)
  end
  return true
end

function M.setup(opts)
  opts = opts or {}
  config.on_action = opts.on_action or config.on_action
  config.on_close = opts.on_close or config.on_close
end

function M.active()
  return last_player
end

function M.get(id)
  return players[id]
end

return M
