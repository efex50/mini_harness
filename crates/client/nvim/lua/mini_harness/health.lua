-- Runtimepath shim: when crates/client/nvim is on 'runtimepath', Neovim
-- discovers this file as mini_harness.health and :checkhealth mini_harness
-- calls the real provider next to this directory.
local here = debug.getinfo(1, 'S').source:sub(2)
local root = vim.fs.dirname(vim.fs.dirname(vim.fs.dirname(here)))
return dofile(root .. '/health.lua')
