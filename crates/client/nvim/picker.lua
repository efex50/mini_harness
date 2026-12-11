-- Compatibility shim: the picker lives in picker/.
local dir = vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p'))
local safe = package.loaded['mh.safe'] or dofile(dir .. '/safe.lua')
package.loaded['mh.safe'] = safe

return safe.load('picker/init')
