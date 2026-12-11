-- Rofi-style floating command palette for the mini-harness Neovim UI.
--
-- Pure Lua, zero external plugins. Stage 1 filters every command from the
-- bridge catalog; Stage 2 shows live argument candidates for commands that
-- take an argument. Styling follows picker.lua so Volt themes and plain
-- Neovim fall through the same groups.
local M = {}

local current = nil

local plugin_dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(plugin_dir .. '/safe.lua')
package.loaded['mh.safe'] = safe

local BUILTIN_COMMANDS = {
  { name = '/help', aliases = {}, usage = '/help', help = 'Show help', busy = 'immediate', takes_arg = false },
  { name = '/backend', aliases = {}, usage = '/backend [name] [--model <id>]', help = 'Switch active backend', busy = 'reject', takes_arg = true },
  { name = '/model', aliases = {}, usage = '/model [model] [reasoning]', help = 'List or switch model & reasoning', busy = 'reject', takes_arg = true },
  { name = '/mode', aliases = {}, usage = '/mode <auto-read|plan|ask|auto-all>', help = 'Switch permission mode', busy = 'immediate', takes_arg = true },
  { name = '/session', aliases = { '/sessions', '/resume' }, usage = '/session [list|new|<id>]', help = 'List, start, or resume sessions', busy = 'reject', takes_arg = true },
  { name = '/compact', aliases = {}, usage = '/compact [focus...]', help = 'Compact conversation into a new session', busy = 'queue_until_idle', takes_arg = true },
  { name = '/settings', aliases = { '/config' }, usage = '/settings [show|...]', help = 'Show or update harness settings', busy = 'immediate', takes_arg = true },
  { name = '/role', aliases = {}, usage = '/role <role> <backend> <model> [reasoning]', help = 'Set subagent role model', busy = 'immediate', takes_arg = true },
  { name = '/subagent', aliases = {}, usage = '/subagent <backend> [--model M] <task>', help = 'Run a one-shot subagent', busy = 'queue_until_idle', takes_arg = true },
  { name = '/primer', aliases = {}, usage = '/primer [status|show|refresh]', help = 'Project primer shared by subagents', busy = 'queue_until_idle', takes_arg = true },
  { name = '/skills', aliases = {}, usage = '/skills [read <name>]', help = 'List loaded skills or read one', busy = 'immediate', takes_arg = true },
  { name = '/workers', aliases = {}, usage = '/workers [selector]', help = 'List connected fleet workers', busy = 'immediate', takes_arg = true },
  { name = '/fleet', aliases = {}, usage = '/fleet [selector]', help = 'List connected fleet workers (alias for /workers)', busy = 'immediate', takes_arg = true },
  { name = '/ls', aliases = {}, usage = '/ls [path]', help = 'List workspace files locally', busy = 'immediate', takes_arg = true },
  { name = '/read', aliases = {}, usage = '/read <path> [offset] [limit]', help = 'Read a workspace file locally', busy = 'immediate', takes_arg = true },
  { name = '/shell', aliases = {}, usage = '/shell [cmd]  or  !<cmd>', help = 'Run a local shell command', busy = 'queue_until_idle', takes_arg = true },
  { name = '/thoughts', aliases = {}, usage = '/thoughts', help = 'Toggle thought display', busy = 'immediate', takes_arg = false },
  { name = '/history', aliases = {}, usage = '/history [limit]', help = 'List saved conversation sessions', busy = 'immediate', takes_arg = true },
  { name = '/status', aliases = {}, usage = '/status', help = 'Show session & policy status', busy = 'immediate', takes_arg = false },
  { name = '/stats', aliases = { '/usage' }, usage = '/stats', help = 'Show token usage & prompt-cache hit rate', busy = 'immediate', takes_arg = false },
  { name = '/debug', aliases = {}, usage = '/debug [level|console|tail|grep|...]', help = 'Inspect and export diagnostics logs', busy = 'immediate', takes_arg = true },
  { name = '/open', aliases = {}, usage = '/open <path>', help = 'Open a workspace file', busy = 'immediate', takes_arg = true },
  { name = '/diff', aliases = {}, usage = '/diff <path>', help = 'Show the diff of a file', busy = 'immediate', takes_arg = true },
  { name = '/servers', aliases = {}, usage = '/servers', help = 'Toggle the servers panel', busy = 'immediate', takes_arg = false },
  { name = '/recordings', aliases = {}, usage = '/recordings', help = 'Toggle the recordings panel', busy = 'immediate', takes_arg = false },
  { name = '/replay', aliases = {}, usage = '/replay [recording]', help = 'Replay a recording', busy = 'immediate', takes_arg = true },
  { name = '/record', aliases = {}, usage = '/record [start|stop]', help = 'Record this conversation', busy = 'immediate', takes_arg = true },
  { name = '/clear', aliases = {}, usage = '/clear', help = 'Clear the screen', busy = 'immediate', takes_arg = false },
  { name = '/exit', aliases = {}, usage = '/exit', help = 'Exit REPL', busy = 'immediate', takes_arg = false },
  { name = '/quit', aliases = {}, usage = '/quit', help = 'Exit REPL', busy = 'immediate', takes_arg = false },
}

local BUILTIN_USAGE = {}
for _, cmd in ipairs(BUILTIN_COMMANDS) do
  BUILTIN_USAGE[cmd.name] = cmd.usage
end

local FIXED_ARGS = {
  primer = {
    { 'status', 'Show current primer status' },
    { 'show', 'Show the project primer' },
    { 'refresh', 'Regenerate the project primer' },
    { 'off', 'Disable the primer' },
    { 'on', 'Enable the primer' },
  },
  skills = {
    { 'read', "Display a skill's SKILL.md body" },
  },
  debug = {
    { 'level', 'Set capture level: level <level> [target]' },
    { 'console', 'Live console threshold (warn|error|off)' },
    { 'tail', 'Show the newest records' },
    { 'grep', 'Search records' },
    { 'clear', 'Empty the log ring' },
    { 'export', 'Write the redacted ring to a file' },
  },
  record = {
    { 'start', 'Start recording' },
    { 'stop', 'Stop recording' },
  },
  mode = {
    { 'auto-read', 'Auto-approve ls/read, prompt on edit/shell' },
    { 'plan', 'Read-only: investigate and plan, reject edits/commands' },
    { 'ask', 'Prompt for every tool permission' },
    { 'auto-all', 'Auto-approve all harness tools' },
  },
}

local CATALOG_ARGS = {
  model = { 'models' },
  backend = { 'backends' },
  mode = { 'modes' },
  session = { 'sessions' },
  sessions = { 'sessions' },
  resume = { 'sessions' },
  history = { 'sessions' },
  role = { 'roles' },
  subagent = { 'backends' },
}

local CATALOG_FIELDS = { 'models', 'backends', 'reasoning', 'modes', 'sessions', 'roles' }

local function ensure_highlights()
  local ok = pcall(require, 'volt.highlights')
  local active = ok
    and vim.fn.hlexists('ExDarkBg') == 1
    and vim.fn.hlexists('ExDarkBorder') == 1

  local function link(name, volt_group, fallback)
    if vim.fn.hlexists(name) == 0 then
      vim.api.nvim_set_hl(0, name, {
        link = active and volt_group or fallback,
        default = true,
      })
    end
  end

  link('MhPickerNormal', 'ExDarkBg', 'NormalFloat')
  link('MhPickerBorder', 'ExDarkBorder', 'FloatBorder')
  link('MhPickerSelection', 'ExBlack2Bg', 'CursorLine')
  link('MhPalettePrompt', 'ExGreen', 'Title')
  link('MhPaletteHint', 'ExLightGrey', 'Comment')
  link('MhPaletteSection', 'ExBlue', 'Title')

  if vim.fn.hlexists('MhPickerMatch') == 0 then
    vim.api.nvim_set_hl(0, 'MhPickerMatch', { link = 'Search', default = true })
  end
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

--- Subsequence score copied from picker.lua so ranking is identical.
local function score(query, text)
  if not query or query == '' then
    return 0
  end
  local q = query:lower()
  local t = (text or ''):lower()
  local qi, ti, total, prev = 1, 1, 0, -1
  while qi <= #q do
    local at = t:find(q:sub(qi, qi), ti, true)
    if not at then
      return nil
    end
    total = total + 1
    if at == prev + 1 then
      total = total + 4
    end
    local before = at > 1 and t:sub(at - 1, at - 1) or ''
    if at == 1 or before:match('[%s/_:%-%.]') then
      total = total + 6
    end
    prev = at
    ti = at + 1
    qi = qi + 1
  end
  return total - (#t - #q) * 0.01
end

local function filter(items, query)
  if not query or query == '' then
    return items
  end
  local out = {}
  for _, entry in ipairs(items) do
    -- A match in the visible label always beats a match buried in help text,
    -- aliases or descriptions; otherwise a short help line can outrank the
    -- command the user is actually typing.
    local at = score(query, entry.label)
    if at then
      at = at + 1000
    elseif entry.search then
      at = score(query, entry.search)
    end
    if at then
      entry.score = at
      out[#out + 1] = entry
    end
  end
  table.sort(out, function(a, b)
    if a.score == b.score then
      return a.label < b.label
    end
    return a.score > b.score
  end)
  return out
end

local function match_positions(query, text)
  local q = query:lower()
  local t = text:lower()
  local ti, spans, span = 1, {}, nil
  for i = 1, #q do
    local at = t:find(q:sub(i, i), ti, true)
    if not at then
      return {}
    end
    if span and at == span[2] + 1 then
      span[2] = at
    else
      span = { at, at }
      spans[#spans + 1] = span
    end
    ti = at + 1
  end
  return spans
end

local function item_value(item)
  if type(item) == 'string' then
    return item, ''
  end
  if type(item) == 'table' then
    local value = item.value or item.id or item.name or item.word or item.insert
    local detail = item.description or item.detail or item.desc or ''
    if value ~= nil then
      return tostring(value), tostring(detail)
    end
  end
  return nil, nil
end

local function normalize_word(value)
  if type(value) == 'string' then
    return value
  end
  if type(value) == 'table' then
    local word = value.word or value.value or value.name or value.id
    if word ~= nil then
      return tostring(word)
    end
  end
  return nil
end

local function add_command(catalog, by_name, raw)
  local name, aliases, help, busy, takes_arg, usage
  if type(raw) == 'string' then
    name, aliases, help = raw, {}, ''
  elseif type(raw) == 'table' then
    name = raw.name or raw.command or raw.value or raw.id
    if type(name) ~= 'string' then
      return
    end
    aliases = {}
    if type(raw.aliases) == 'table' then
      for _, alias in ipairs(raw.aliases) do
        aliases[#aliases + 1] = tostring(alias)
      end
    elseif type(raw.aliases) == 'string' then
      aliases[1] = raw.aliases
    end
    help = raw.help or raw.description or raw.detail or ''
    busy = raw.busy_policy or raw.busy or raw.policy
    takes_arg = raw.takes_arg
    usage = raw.usage
  else
    return
  end

  if name:sub(1, 1) ~= '/' then
    name = '/' .. name
  end
  for i, alias in ipairs(aliases) do
    if alias:sub(1, 1) ~= '/' then
      aliases[i] = '/' .. alias
    end
  end

  local cmd = by_name[name]
  if not cmd then
    cmd = { name = name, aliases = {}, help = '', busy_policy = nil, takes_arg = false, usage = nil }
    by_name[name] = cmd
    catalog.commands[#catalog.commands + 1] = cmd
  end
  if help ~= '' then
    cmd.help = help
  end
  if #aliases > 0 then
    cmd.aliases = aliases
  end
  if busy ~= nil then
    cmd.busy_policy = busy
  end
  if usage ~= nil and usage ~= '' then
    cmd.usage = usage
  end

  local short = name:sub(2)
  if takes_arg ~= nil then
    cmd.takes_arg = takes_arg == true
  else
    cmd.takes_arg = cmd.takes_arg
      or FIXED_ARGS[short] ~= nil
      or (catalog.args[short] ~= nil and #catalog.args[short] > 0)
  end
  if cmd.usage == nil then
    cmd.usage = BUILTIN_USAGE[name]
  end
  return cmd
end

local function add_catalog_item(catalog, maps, key, value, detail)
  value = value and tostring(value) or ''
  if value == '' then
    return
  end
  maps[key] = maps[key] or {}
  local entry = maps[key][value]
  if entry then
    if detail and detail ~= '' then
      entry.detail = detail
    end
    return
  end
  entry = { value = value, detail = detail or '' }
  maps[key][value] = entry
  catalog[key] = catalog[key] or {}
  catalog[key][#catalog[key] + 1] = entry
end

local function merge_catalog(catalog, by_name, maps, src, external)
  if type(src) ~= 'table' then
    return
  end

  for _, field in ipairs({ 'args', 'completions', 'arguments' }) do
    local mapping = src[field]
    if type(mapping) == 'table' then
      for key, list in pairs(mapping) do
        local name = tostring(key):gsub('^/', '')
        local alias_key = 'args:' .. name
        if type(list) == 'table' then
          for _, item in ipairs(list) do
            local word = normalize_word(item)
            if word then
              add_catalog_item(catalog, maps, alias_key, word, '')
            end
          end
        else
          local word = normalize_word(list)
          if word then
            add_catalog_item(catalog, maps, alias_key, word, '')
          end
        end
        if catalog[alias_key] then
          catalog.args[name] = catalog[alias_key]
        end
      end
    end
  end

  local commands = src.commands or src.slash or src.slash_commands
  if type(commands) == 'table' then
    for _, raw in ipairs(commands) do
      local cmd = add_command(catalog, by_name, raw)
      if cmd and external then
        external[cmd.name] = true
      end
    end
  elseif type(src.items) == 'table' then
    for _, raw in ipairs(src.items) do
      if type(raw) == 'string' or (type(raw) == 'table' and (raw.name or raw.command)) then
        local cmd = add_command(catalog, by_name, raw)
        if cmd and external then
          external[cmd.name] = true
        end
      end
    end
  end

  for _, key in ipairs(CATALOG_FIELDS) do
    local list = src[key]
    if type(list) == 'table' then
      for _, item in ipairs(list) do
        local value, detail = item_value(item)
        if value then
          add_catalog_item(catalog, maps, key, value, detail)
        end
      end
    end
  end
end

local function resolve_catalog(opts)
  local catalog = { commands = {}, args = {} }
  local by_name, maps = {}, {}
  local external = {}
  for _, cmd in ipairs(BUILTIN_COMMANDS) do
    add_command(catalog, by_name, cmd)
  end

  local prompt = package.loaded['mh.prompt']
  if type(prompt) ~= 'table' then
    local ok, loaded = pcall(require, 'prompt')
    if not ok then
      ok, loaded = pcall(require, 'mh.prompt')
    end
    if ok then
      prompt = loaded
    end
  end
  if type(prompt) == 'table' and type(prompt.catalog) == 'function' then
    local ok, base = pcall(prompt.catalog)
    if ok then
      merge_catalog(catalog, by_name, maps, base, external)
    end
  end

  if type(_G.MhCatalog) == 'table' then
    merge_catalog(catalog, by_name, maps, _G.MhCatalog, external)
  end
  if type(vim.g.mh_catalog) == 'table' then
    merge_catalog(catalog, by_name, maps, vim.g.mh_catalog, external)
  end
  if type(opts.catalog) == 'table' then
    merge_catalog(catalog, by_name, maps, opts.catalog, external)
  end
  merge_catalog(catalog, by_name, maps, opts, external)

  -- An authoritative catalog decides which commands exist; built-ins only
  -- fill in descriptions, aliases and usage. With no catalog at all, keep the
  -- built-ins so the palette still works by itself.
  if next(external) then
    local kept = {}
    for _, cmd in ipairs(catalog.commands) do
      if external[cmd.name] then
        kept[#kept + 1] = cmd
      end
    end
    catalog.commands = kept
  end

  return catalog
end

local function find_command(catalog, token)
  if type(token) ~= 'string' or token == '' then
    return nil
  end
  local name = token:sub(1, 1) == '/' and token or ('/' .. token)
  for _, cmd in ipairs(catalog.commands) do
    if cmd.name == name then
      return cmd
    end
    for _, alias in ipairs(cmd.aliases) do
      if alias == name then
        return cmd
      end
    end
  end
  return nil
end

local function command_items(catalog)
  local out = {}
  for _, cmd in ipairs(catalog.commands) do
    local aliases = #cmd.aliases > 0 and table.concat(cmd.aliases, ' ') or ''
    out[#out + 1] = {
      kind = 'command',
      label = cmd.name,
      detail = cmd.help or '',
      command = cmd,
      search = cmd.name:sub(2) .. ' ' .. aliases .. ' ' .. (cmd.help or ''),
    }
  end
  return out
end

local function arg_items(catalog, cmd)
  local short = cmd.name:gsub('^/', '')
  local out, seen = {}, {}
  local function add(value, detail)
    value = value and tostring(value) or ''
    if value == '' or seen[value] then
      return
    end
    seen[value] = true
    out[#out + 1] = {
      kind = 'arg',
      value = value,
      label = value,
      detail = detail or '',
      command = cmd,
      search = value .. ' ' .. (detail or ''),
    }
  end

  for _, fixed in ipairs(FIXED_ARGS[short] or {}) do
    add(fixed[1], fixed[2])
  end
  for _, key in ipairs(CATALOG_ARGS[short] or {}) do
    for _, item in ipairs(catalog[key] or {}) do
      add(item.value, item.detail)
    end
  end
  for _, item in ipairs((catalog.args and catalog.args[short]) or {}) do
    add(item.value, item.detail)
  end
  return out
end

local function scratch(modifiable)
  local buf = vim.api.nvim_create_buf(false, true)
  safe.set_bo(buf, 'buftype', 'nofile')
  safe.set_bo(buf, 'bufhidden', 'wipe')
  safe.set_bo(buf, 'swapfile', false)
  safe.set_bo(buf, 'undolevels', -1)
  safe.set_bo(buf, 'modeline', false)
  safe.set_bo(buf, 'modifiable', modifiable == true)
  return buf
end

local function set_lines(buf, lines)
  safe.set_lines(buf, 0, -1, lines)
end

local function dimensions()
  local columns = math.max(1, vim.o.columns)
  local lines = math.max(1, vim.o.lines)
  local total_w = math.min(120, math.max(40, columns - 6))
  total_w = math.min(total_w, math.max(20, columns - 2))
  local total_h = math.min(34, math.max(12, lines - 6))
  total_h = math.min(total_h, math.max(8, lines - 2))
  local row = math.max(0, math.floor((lines - total_h) / 2) - 1)
  local col = math.max(0, math.floor((columns - total_w) / 2) - 1)
  local body_h = math.max(4, total_h - 3)
  local body_row = row + 3

  if columns >= 100 then
    local list_w = math.max(24, math.floor(total_w * 0.46))
    list_w = math.min(list_w, math.max(18, total_w - 22))
    return {
      horizontal = true,
      total_w = total_w,
      total_h = total_h,
      row = row,
      col = col,
      body_row = body_row,
      body_h = body_h,
      list_w = list_w,
      list_h = body_h,
      preview_w = math.max(18, total_w - list_w - 3),
      preview_h = body_h,
    }
  end

  local list_h = math.max(3, math.floor((body_h - 3) / 2))
  return {
    horizontal = false,
    total_w = total_w,
    total_h = total_h,
    row = row,
    col = col,
    body_row = body_row,
    body_h = body_h,
    list_w = total_w,
    list_h = list_h,
    preview_w = total_w,
    preview_h = math.max(3, body_h - list_h - 3),
  }
end

local function busy_text(value)
  if value == nil or value == '' then
    return '(unknown)'
  end
  if type(value) == 'table' then
    value = value.policy or value.name or value.type or tostring(value)
  end
  local text = tostring(value):gsub('_', ' ')
  return (text:gsub('^%l', function(c)
    return c:upper()
  end))
end

local function usage_for(cmd)
  return cmd.usage or BUILTIN_USAGE[cmd.name] or (cmd.name .. (cmd.takes_arg and ' <arg>' or ''))
end

local function set_title(win, text)
  if win and vim.api.nvim_win_is_valid(win) then
    pcall(vim.api.nvim_win_set_config, win, {
      title = ' ' .. text .. ' ',
      title_pos = 'center',
    })
  end
end

local function clear_ns(buf, ns)
  pcall(vim.api.nvim_buf_clear_namespace, buf, ns, 0, -1)
end

local function render_input(p)
  if p.closed then
    return
  end
  clear_ns(p.input_buf, p.input_ns)
  local line = p.line or ''
  local virt = { { '❯ ', 'MhPalettePrompt' } }
  if line == '' then
    virt[#virt + 1] = { '/...', 'MhPaletteHint' }
  elseif not line:match('^[/!]') then
    -- Keep the bar visually a slash command even when the user types the
    -- command name without its leading slash.
    virt[#virt + 1] = { '/', 'MhPalettePrompt' }
  end
  pcall(vim.api.nvim_buf_set_extmark, p.input_buf, p.input_ns, 0, 0, {
    virt_text = virt,
    virt_text_pos = 'inline',
    hl_mode = 'combine',
  })
end

local function render_list(p)
  if p.closed then
    return
  end
  local total = #p.full
  if total == 0 then
    set_lines(p.list_buf, { '  (no matches)' })
    clear_ns(p.list_buf, p.ns)
    p.offset = 0
    return
  end

  local rows = math.max(1, p.dims.list_h)
  p.index = clamp(p.index, 1, total)
  if p.index < p.offset + 1 then
    p.offset = p.index - 1
  elseif p.index > p.offset + rows then
    p.offset = p.index - rows
  end
  p.offset = clamp(p.offset, 0, math.max(0, total - rows))

  local lines, spans = {}, {}
  for i = p.offset + 1, math.min(total, p.offset + rows) do
    local entry = p.full[i]
    local prefix = i == p.index and '▸ ' or '  '
    local body = prefix .. entry.label
    if entry.detail and entry.detail ~= '' then
      body = body .. '  ' .. entry.detail
    end
    lines[#lines + 1] = body
    if (p.query or '') ~= '' then
      for _, span in ipairs(match_positions(p.query, body)) do
        spans[#spans + 1] = { row = #lines - 1, start = span[1] - 1, finish = span[2] }
      end
    end
  end

  set_lines(p.list_buf, lines)
  clear_ns(p.list_buf, p.ns)
  for _, span in ipairs(spans) do
    pcall(vim.api.nvim_buf_set_extmark, p.list_buf, p.ns, span.row, span.start, {
      end_col = span.finish,
      hl_group = 'MhPickerMatch',
    })
  end
  safe.set_cursor(p.list_win, { p.index - p.offset, 0 })
end

local function render_preview(p)
  if p.closed then
    return
  end
  local entry = p.full[p.index]
  local lines = {}

  if p.stage == 1 then
    if not entry then
      lines = { '  (no command selected)' }
    else
      local cmd = entry.command
      local aliases = #cmd.aliases > 0 and table.concat(cmd.aliases, ', ') or '(none)'
      lines = {
        'Usage',
        '  ' .. usage_for(cmd),
        '',
        'Aliases',
        '  ' .. aliases,
        '',
        'Busy policy',
        '  ' .. busy_text(cmd.busy_policy),
        '',
        'Arguments',
        '  ' .. (cmd.takes_arg and 'takes an argument' or 'no arguments'),
        '',
        'Help',
        '  ' .. (cmd.help ~= '' and cmd.help or '(no help)'),
        '',
        'Keys',
        '  <CR> run or start arguments · <Tab> fill',
        '  <C-e> edit in prompt · <Esc> cancel',
      }
    end
  else
    local cmd = p.cmd
    lines = {
      'Command',
      '  ' .. cmd.name,
      '',
      'Usage',
      '  ' .. usage_for(cmd),
      '',
      'Typed',
      '  ' .. ((p.line or '') ~= '' and p.line or '(empty)'),
      '',
    }
    if entry then
      lines[#lines + 1] = 'Selected'
      lines[#lines + 1] = '  ' .. entry.value
      if entry.detail ~= '' then
        lines[#lines + 1] = '  ' .. entry.detail
      end
      lines[#lines + 1] = ''
    end
    lines[#lines + 1] = 'Help'
    lines[#lines + 1] = '  ' .. (cmd.help ~= '' and cmd.help or '(no help)')
    lines[#lines + 1] = ''
    lines[#lines + 1] = 'Keys'
    lines[#lines + 1] = '  <CR> run · <Tab> complete · <C-e> edit · <Esc> cancel'
  end

  set_lines(p.preview_buf, lines)
  clear_ns(p.preview_buf, p.preview_ns)
  for row, line in ipairs(lines) do
    if line:match('^[A-Z][A-Za-z ]+$') then
      pcall(vim.api.nvim_buf_set_extmark, p.preview_buf, p.preview_ns, row - 1, 0, {
        end_col = #line,
        hl_group = 'MhPaletteSection',
      })
    end
  end
  safe.set_cursor(p.preview_win, { 1, 0 })
end

local function update_titles(p)
  if p.stage == 1 then
    set_title(p.input_win, 'Command Palette')
    set_title(p.list_win, 'Commands')
  else
    set_title(p.input_win, 'Arguments · ' .. (p.cmd_token or p.cmd.name))
    set_title(p.list_win, 'Arguments · ' .. p.cmd.name)
  end
  set_title(p.preview_win, 'Preview')
end

local function refresh(p)
  if p.closed then
    return
  end
  local line = p.line or ''
  local token, arg = line:match('^(/%S+)%s(.*)$')
  local cmd = token and find_command(p.catalog, token) or nil

  if cmd then
    p.stage = 2
    p.cmd = cmd
    p.cmd_token = token
    p.arg = arg or ''
  else
    p.stage = 1
    p.cmd = nil
    p.cmd_token = nil
    p.arg = nil
  end

  local source
  local query
  if p.stage == 1 then
    p.query = line:match('^/%S*$') and line:sub(2) or line
    query = p.query
    source = command_items(p.catalog)
  else
    p.query = vim.trim(p.arg or '')
    query = p.query
    source = arg_items(p.catalog, p.cmd)
  end

  local key = p.stage .. '\0' .. query
  local filtered = filter(source, query)
  if key ~= p.last_key then
    p.index = 1
    p.offset = 0
    p.last_key = key
  end
  p.full = filtered
  p.index = clamp(p.index, 1, math.max(1, #filtered))

  render_list(p)
  render_preview(p)
  render_input(p)
  update_titles(p)
end

local function set_input(p, line)
  if p.closed then
    return
  end
  line = tostring(line or ''):gsub('[\r\n]', ' ')
  p.syncing = true
  p.line = line
  safe.set_lines(p.input_buf, 0, -1, { line })
  p.syncing = false
  p.last_key = nil
  p.index = 1
  safe.set_cursor(p.input_win, { 1, #line })
  refresh(p)
end

local function on_input_changed(p)
  if p.closed or p.syncing then
    return
  end
  if not vim.api.nvim_buf_is_valid(p.input_buf) then
    return
  end
  local line = vim.api.nvim_buf_get_lines(p.input_buf, 0, 1, false)[1] or ''
  if line == p.line then
    return
  end
  p.line = line
  p.last_key = nil
  refresh(p)
end

local function navigate(p, delta)
  if p.closed or #p.full == 0 then
    return
  end
  p.index = clamp(p.index + delta, 1, #p.full)
  render_list(p)
  render_preview(p)
end

local function restore_origin(p)
  local tab, win = p.origin_tab, p.origin_win
  if tab and vim.api.nvim_tabpage_is_valid(tab) and vim.api.nvim_get_current_tabpage() ~= tab then
    pcall(vim.api.nvim_set_current_tabpage, tab)
  end
  if win and vim.api.nvim_win_is_valid(win) then
    pcall(vim.api.nvim_set_current_win, win)
  end
end

local function execute(p, line)
  local callback = p.opts and p.opts.on_execute
  M.close(p)
  if callback then
    pcall(callback, line)
  end
  return line
end

local function map_input(p, lhs, fn, desc)
  vim.keymap.set({ 'i', 'n' }, lhs, function()
    if p.closed or current ~= p then
      return
    end
    fn()
  end, { buffer = p.input_buf, silent = true, nowait = true, desc = desc })
end

local function map_list(p, lhs, fn, desc)
  vim.keymap.set('n', lhs, function()
    if p.closed or current ~= p then
      return
    end
    fn()
  end, { buffer = p.list_buf, silent = true, nowait = true, desc = desc })
end

function M.open(opts)
  opts = opts or {}
  if current and not current.closed then
    M.close(current)
  end
  ensure_highlights()

  local dims = dimensions()
  local input_buf = scratch(true)
  local list_buf = scratch(false)
  local preview_buf = scratch(false)
  safe.set_bo(input_buf, 'filetype', 'mh_palette')

  local p = {
    opts = opts,
    catalog = resolve_catalog(opts),
    dims = dims,
    stage = 1,
    line = '',
    query = '',
    arg = nil,
    full = {},
    index = 1,
    offset = 0,
    last_key = nil,
    closed = false,
    syncing = false,
    input_buf = input_buf,
    list_buf = list_buf,
    preview_buf = preview_buf,
    input_ns = vim.api.nvim_create_namespace('mh_palette_input'),
    ns = vim.api.nvim_create_namespace('mh_palette_list'),
    preview_ns = vim.api.nvim_create_namespace('mh_palette_preview'),
    origin_win = vim.api.nvim_get_current_win(),
    origin_tab = vim.api.nvim_get_current_tabpage(),
  }

  local input_win = vim.api.nvim_open_win(input_buf, true, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' Command Palette ',
    title_pos = 'center',
    width = dims.total_w,
    height = 1,
    row = dims.row,
    col = dims.col,
  })
  local list_win = vim.api.nvim_open_win(list_buf, false, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' Commands ',
    title_pos = 'center',
    width = dims.list_w,
    height = dims.list_h,
    row = dims.body_row,
    col = dims.col,
  })
  local preview_win = vim.api.nvim_open_win(preview_buf, false, {
    relative = 'editor',
    style = 'minimal',
    border = 'rounded',
    title = ' Preview ',
    title_pos = 'center',
    width = dims.preview_w,
    height = dims.preview_h,
    row = dims.horizontal and dims.body_row or (dims.body_row + dims.list_h + 3),
    col = dims.horizontal and (dims.col + dims.list_w + 3) or dims.col,
  })

  p.input_win = input_win
  p.list_win = list_win
  p.preview_win = preview_win

  for _, win in ipairs({ input_win, list_win, preview_win }) do
    vim.w[win].mh_palette = true
    safe.set_wo(win, 'winhl', 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder')
    safe.set_wo(win, 'number', false)
    safe.set_wo(win, 'relativenumber', false)
    safe.set_wo(win, 'signcolumn', 'no')
    safe.set_wo(win, 'foldcolumn', '0')
  end
  safe.set_wo(list_win, 'cursorline', true)
  safe.set_wo(list_win, 'winhl', 'Normal:MhPickerNormal,FloatBorder:MhPickerBorder,CursorLine:MhPickerSelection')
  safe.set_wo(list_win, 'wrap', false)
  safe.set_wo(preview_win, 'wrap', true)
  safe.set_wo(input_win, 'wrap', false)

  map_input(p, '<CR>', function()
    M.select(p)
  end, 'run or start arguments')
  map_input(p, '<Tab>', function()
    M.accept_tab(p)
  end, 'complete')
  map_input(p, '<C-e>', function()
    M.edit_in_prompt(p)
  end, 'edit in prompt')
  map_input(p, '<Esc>', function()
    M.close(p)
  end, 'cancel')
  map_input(p, '<C-c>', function()
    M.close(p)
  end, 'cancel')
  map_input(p, '<C-n>', function()
    navigate(p, 1)
  end, 'next')
  map_input(p, '<Down>', function()
    navigate(p, 1)
  end, 'next')
  map_input(p, '<C-p>', function()
    navigate(p, -1)
  end, 'previous')
  map_input(p, '<Up>', function()
    navigate(p, -1)
  end, 'previous')

  map_list(p, '<CR>', function()
    M.select(p)
  end, 'run or start arguments')
  map_list(p, '<Tab>', function()
    M.accept_tab(p)
  end, 'complete')
  map_list(p, '<C-e>', function()
    M.edit_in_prompt(p)
  end, 'edit in prompt')
  map_list(p, '<Esc>', function()
    M.close(p)
  end, 'cancel')
  map_list(p, 'q', function()
    M.close(p)
  end, 'cancel')
  map_list(p, '<C-n>', function()
    navigate(p, 1)
  end, 'next')
  map_list(p, '<C-p>', function()
    navigate(p, -1)
  end, 'previous')
  map_list(p, 'j', function()
    navigate(p, 1)
  end, 'next')
  map_list(p, 'k', function()
    navigate(p, -1)
  end, 'previous')

  vim.api.nvim_create_autocmd({ 'TextChanged', 'TextChangedI' }, {
    buffer = input_buf,
    callback = function()
      on_input_changed(p)
    end,
    desc = 'mini-harness palette live filter',
  })
  vim.api.nvim_create_autocmd('WinClosed', {
    pattern = { tostring(input_win), tostring(list_win), tostring(preview_win) },
    callback = function()
      if not p.closed then
        M.close(p)
      end
    end,
    desc = 'mini-harness palette cleanup',
  })

  current = p
  local line = opts.query or opts.line or opts.text or ''
  if type(line) ~= 'string' then
    line = tostring(line)
  end
  p.syncing = true
  p.line = line
  safe.set_lines(input_buf, 0, -1, { line })
  p.syncing = false
  refresh(p)
  safe.set_cursor(input_win, { 1, #line })
  pcall(vim.cmd, 'startinsert')
  return p
end

function M.is_open()
  return current ~= nil
    and not current.closed
    and current.input_win ~= nil
    and vim.api.nvim_win_is_valid(current.input_win)
end

function M.close(p)
  p = (type(p) == 'table' and p) or current
  if not p or p.closed then
    return
  end
  if vim.api.nvim_get_mode().mode:sub(1, 1) == 'i' then
    pcall(vim.cmd, 'stopinsert')
  end
  p.closed = true
  for _, win in ipairs({ p.input_win, p.list_win, p.preview_win }) do
    safe.close_win(win, true)
  end
  for _, buf in ipairs({ p.input_buf, p.list_buf, p.preview_buf }) do
    safe.del_buf(buf)
  end
  if current == p then
    current = nil
  end
  restore_origin(p)
end

function M.set_query(text, p)
  p = (type(p) == 'table' and p) or current
  if not p or p.closed then
    return nil
  end
  set_input(p, text == nil and '' or tostring(text))
  return p.line
end

function M.select(p)
  p = (type(p) == 'table' and p) or current
  if not p or p.closed then
    return nil
  end
  local entry = p.full[p.index]

  if p.stage == 1 then
    if not entry then
      return nil
    end
    local cmd = entry.command
    if cmd.takes_arg then
      set_input(p, cmd.name .. ' ')
      return nil
    end
    return execute(p, cmd.name)
  end

  if vim.trim(p.arg or '') == '' then
    return nil
  end
  return execute(p, p.line)
end

function M.accept_tab(p)
  p = (type(p) == 'table' and p) or current
  if not p or p.closed then
    return nil
  end
  local entry = p.full[p.index]

  if p.stage == 1 then
    if not entry then
      return nil
    end
    local cmd = entry.command
    if cmd.takes_arg then
      local line = cmd.name .. ' '
      set_input(p, line)
      return line
    end
    set_input(p, cmd.name)
    return cmd.name
  end

  if not entry then
    return nil
  end
  local line = (p.cmd_token or p.cmd.name) .. ' ' .. entry.value
  set_input(p, line)
  return line
end

function M.edit_in_prompt(p)
  p = (type(p) == 'table' and p) or current
  if not p or p.closed then
    return nil
  end
  local line = p.line or ''
  if line ~= '' and not line:match('^[/!]') then
    -- Match the input bar's visual slash prefix.
    line = '/' .. line
  end
  local callback = p.opts and p.opts.on_edit
  M.close(p)
  if callback then
    pcall(callback, line)
  end
  return line
end

ensure_highlights()

return M
