-- Pure picker data model: normalization, filtering, selection and account
-- cycling. No Neovim API calls, so it is directly testable.
local M = {}

local MAX_ITEMS = 5000

function M.clamp(n, lo, hi)
  if n < lo then
    return lo
  end
  if n > hi then
    return hi
  end
  return n
end

--- Subsequence score. Returns nil when query is not a subsequence.
function M.score(query, text)
  if not query or query == '' then
    return 0
  end
  local q = query:lower()
  local t = (text or ''):lower()
  local qi, ti, score, prev = 1, 1, 0, -1
  while qi <= #q do
    local at = t:find(q:sub(qi, qi), ti, true)
    if not at then
      return nil
    end
    score = score + 1
    if at == prev + 1 then
      score = score + 4
    end
    local before = at > 1 and t:sub(at - 1, at - 1) or ''
    if at == 1 or before:match('[%s/_:%-%.]') then
      score = score + 6
    end
    prev = at
    ti = at + 1
    qi = qi + 1
  end
  return score - (#t - #q) * 0.01
end

function M.match_positions(query, text)
  local q = query:lower()
  local t = text:lower()
  local ti, spans, current = 1, {}, nil
  for i = 1, #q do
    local at = t:find(q:sub(i, i), ti, true)
    if not at then
      return {}
    end
    if current and at == current[2] + 1 then
      current[2] = at
    else
      current = { at, at }
      spans[#spans + 1] = current
    end
    ti = at + 1
  end
  return spans
end

--- Returns nil for anything that is neither a string nor a table.
function M.normalize(item)
  if type(item) == 'string' then
    return { label = item, detail = '', item = item, header = false }
  end
  if type(item) ~= 'table' then
    return nil
  end
  local label = item.label or item.name or item.value or tostring(item)
  local detail = item.detail or item.description or item.menu or ''
  return {
    label = tostring(label),
    detail = tostring(detail),
    item = item,
    header = item.header == true,
    focusable = item.header == true and item.focusable == true,
  }
end

--- Plain headers are labels; focusable (backend) headers can be selected.
function M.is_selectable(entry)
  return entry ~= nil and (not entry.header or entry.focusable == true)
end

function M.find_selectable(full, start_idx, step)
  local n = #full
  if n == 0 then
    return nil
  end
  local i = M.clamp(start_idx, 1, n)
  while i >= 1 and i <= n do
    if M.is_selectable(full[i]) then
      return i
    end
    i = i + step
  end
  return nil
end

function M.has_headers(entries)
  for _, entry in ipairs(entries) do
    if entry.header then
      return true
    end
  end
  return false
end

function M.is_current(entry, opts)
  if not entry or entry.header or type(entry.item) ~= 'table' or not opts then
    return false
  end
  local item = entry.item
  if item.active == true or item.current == true then
    return true
  end
  if type(opts.current) == 'string' and opts.current ~= '' then
    if item.id ~= opts.current and item.value ~= opts.current then
      return false
    end
    if type(item.backend) == 'string' and item.backend ~= '' and type(opts.backend) == 'string' and opts.backend ~= '' then
      return item.backend == opts.backend
    end
    return true
  end
  return false
end

--- Backend a header or model row belongs to, or nil.
function M.backend_of(entry)
  local item = entry and entry.item
  if type(item) ~= 'table' then
    return nil
  end
  local backend = item.backend or item.group
  if type(backend) == 'string' and backend ~= '' then
    return backend
  end
  return nil
end

--- Account records with a usable name, ordered by priority (lower first).
function M.accounts(group)
  local out = {}
  if type(group) ~= 'table' or type(group.accounts) ~= 'table' then
    return out
  end
  for _, account in ipairs(group.accounts) do
    if type(account) == 'table' and type(account.name) == 'string' and account.name ~= '' then
      out[#out + 1] = account
    end
  end
  table.sort(out, function(a, b)
    local pa, pb = tonumber(a.priority) or 100, tonumber(b.priority) or 100
    if pa == pb then
      return a.name < b.name
    end
    return pa < pb
  end)
  return out
end

function M.account(group, name)
  for _, account in ipairs(M.accounts(group)) do
    if account.name == name then
      return account
    end
  end
  return nil
end

--- The account the bridge currently has selected for this group.
function M.committed(group)
  local selected = type(group) == 'table' and group.selected_account or nil
  if type(selected) == 'string' and selected ~= '' then
    return selected
  end
  return 'auto'
end

--- 'auto' followed by the enabled accounts. Exhausted accounts stay selectable.
function M.choices(group)
  local out = { 'auto' }
  for _, account in ipairs(M.accounts(group)) do
    if account.enabled ~= false then
      out[#out + 1] = account.name
    end
  end
  return out
end

--- Next choice in the ring "auto -> enabled accounts -> auto".
function M.cycle_account(entry, step, current)
  local group = entry and entry.group
  local ring = M.choices(group)
  current = current or M.committed(group)
  local at = 1
  for i, name in ipairs(ring) do
    if name == current then
      at = i
      break
    end
  end
  return ring[((at - 1 + (step or 1)) % #ring) + 1]
end

--- Backend id -> private shallow copy of its group.
function M.index_groups(groups)
  local out = {}
  if type(groups) ~= 'table' then
    return out
  end
  for _, group in ipairs(groups) do
    if type(group) == 'table' and type(group.backend) == 'string' then
      local copy = {}
      for k, v in pairs(group) do
        copy[k] = v
      end
      out[group.backend] = copy
    end
  end
  return out
end

local function by_score(a, b)
  if a.score == b.score then
    return a.label < b.label
  end
  return a.score > b.score
end

--- Filter at most 5,000 items and rank by subsequence score. `groups` is an
--- optional backend -> group map that attaches account data to headers.
function M.filter(items, query, groups)
  local source = type(items) == 'table' and items or {}
  local limit = math.min(#source, MAX_ITEMS)
  local normalized = {}
  local has_headers = false
  for i = 1, limit do
    local entry = M.normalize(source[i])
    if entry then
      if entry.header then
        has_headers = true
        local group = groups and groups[M.backend_of(entry) or '']
        if group then
          entry.group = group
          entry.focusable = group.focusable ~= false
        end
      end
      normalized[#normalized + 1] = entry
    end
  end

  if not query or query == '' then
    for _, entry in ipairs(normalized) do
      entry.score = 1
    end
    return normalized
  end

  if not has_headers then
    local out = {}
    for _, entry in ipairs(normalized) do
      local score = M.score(query, entry.label .. ' ' .. entry.detail)
      if score then
        entry.score = score
        out[#out + 1] = entry
      end
    end
    table.sort(out, by_score)
    return out
  end

  local sections = {}
  local current = nil
  for _, entry in ipairs(normalized) do
    if entry.header then
      current = { header = entry, children = {} }
      sections[#sections + 1] = current
    else
      if not current then
        current = { header = nil, children = {} }
        sections[#sections + 1] = current
      end
      local score = M.score(query, entry.label .. ' ' .. entry.detail)
      if score then
        entry.score = score
        current.children[#current.children + 1] = entry
      end
    end
  end

  local out = {}
  for _, section in ipairs(sections) do
    local header = section.header
    local header_score
    if header and header.focusable then
      header_score = M.score(query, header.label) or M.score(query, M.backend_of(header) or '')
    end
    if #section.children > 0 or header_score then
      table.sort(section.children, by_score)
      if header then
        header.score = section.children[1] and section.children[1].score or header_score
        out[#out + 1] = header
      end
      vim.list_extend(out, section.children)
    end
  end
  return out
end

--- Drop the rows below folded focusable headers.
function M.apply_fold(entries, folded)
  local out, hidden = {}, false
  for _, entry in ipairs(entries) do
    if entry.header then
      hidden = entry.focusable and folded[M.backend_of(entry) or ''] == true
      entry.folded = hidden
      out[#out + 1] = entry
    elseif not hidden then
      out[#out + 1] = entry
    end
  end
  return out
end

return M
