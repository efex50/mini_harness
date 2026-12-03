-- Health provider for the mini-harness native Neovim frontend.
--
-- Use M.check() (or :MhHealth) directly. When this file is placed on the
-- runtimepath as lua/mini_harness/health.lua, Neovim also exposes it as
--   :checkhealth mini_harness
local M = {}

local function nvim_version_ok()
  local v = vim.version()
  return v.major > 0 or (v.major == 0 and v.minor >= 10)
end

local function parser_available()
  local ok = pcall(function()
    vim.treesitter.language.add('markdown')
  end)
  if ok then
    return true
  end
  return pcall(function()
    vim.treesitter.language.inspect('markdown')
  end)
end

--- Pure inspection used by tests and the health UI.
function M.checks()
  local version = vim.version()
  local checks = {
    {
      name = 'Neovim >= 0.10',
      ok = nvim_version_ok(),
      detail = ('%d.%d.%d'):format(version.major, version.minor, version.patch),
    },
    {
      name = 'No Neovim RPC server exposed',
      ok = vim.v.servername == '',
      detail = vim.v.servername == '' and 'v:servername is empty' or ('v:servername = ' .. tostring(vim.v.servername)),
    },
    {
      name = 'exrc disabled',
      ok = vim.o.exrc == false,
      detail = 'exrc=' .. tostring(vim.o.exrc),
    },
    {
      name = 'modeline disabled',
      ok = vim.o.modeline == false,
      detail = 'modeline=' .. tostring(vim.o.modeline),
    },
    {
      name = 'shada disabled',
      ok = vim.o.shadafile == 'NONE',
      detail = 'shadafile=' .. tostring(vim.o.shadafile),
    },
    {
      name = 'Bundled markdown treesitter parser',
      ok = parser_available(),
      detail = 'markdown parser available',
    },
  }
  return checks
end

function M.check()
  local checks = M.checks()
  if vim.health and vim.health.start then
    vim.health.start('mini_harness')
    for _, check in ipairs(checks) do
      if check.ok then
        vim.health.ok(check.name .. ': ' .. check.detail)
      else
        vim.health.error(check.name .. ': ' .. check.detail)
      end
    end
    return checks
  end
  for _, check in ipairs(checks) do
    print(('%s %s: %s'):format(check.ok and 'OK' or 'ERROR', check.name, check.detail))
  end
  return checks
end

function M.setup()
  pcall(vim.api.nvim_create_user_command, 'MhHealth', function()
    M.check()
  end, { desc = 'mini-harness health check' })
end

return M
