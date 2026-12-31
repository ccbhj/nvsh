-- ~/.config/nvsh/init.lua
-- Primary configuration for nvsh (loaded automatically via NVIM_APPNAME=nvsh).
-- Keep this file lightweight so shell startup stays fast (<100ms).

-- 1. Core nvsh options (read before Session 1 starts; no autocmd wrapper needed)
_G.nvsh_config = {
  lsp = {
    enabled = true,
    autotrigger = true, -- set false if you load blink.cmp or nvim-cmp
  },
  shell = {
    -- Auto-load shell RC files on each new session (default: false for fast/clean startup).
    --   rc = false                                                     -- disabled (default)
    --   rc = true                                                      -- source ~/.bashrc if present
    --   rc = "~/.nvshrc"                                              -- source one required file
    --   rc = { "~/.bashrc", { path = "~/.nvshrc", optional = true } } -- source list in order
    rc = false,
  },
  -- Optional custom Execution decoration hook (never mutates buffer text):
  -- decorate_execution = function(buf, meta) end,
}

-- 2. Shell-friendly Vim options
vim.opt.ignorecase = true
vim.opt.smartcase = true
vim.opt.clipboard = "unnamedplus"
vim.opt.timeoutlen = 300
vim.opt.termguicolors = true

-- 3. Personal keymaps (examples — customize freely)
-- vim.keymap.set("i", "jk", "<Esc>", { desc = "Exit Insert Mode" })

-- 4. Selectively reuse your theme or keymaps from ~/.config/nvim (optional)
--    Prefer importing only specific Lua modules instead of full IDE plugins:
--
-- local nvim_lua = vim.fn.expand("~/.config/nvim/lua")
-- if vim.fn.isdirectory(nvim_lua) == 1 then
--   package.path = nvim_lua .. "/?.lua;" .. nvim_lua .. "/?/init.lua;" .. package.path
--   pcall(require, "config.keymaps")
-- end

-- 5. Optional lightweight Neovim plugins isolated under ~/.local/share/nvsh
--    (e.g., colorscheme, flash.nvim, nvim-surround, mini.ai via lazy.nvim):
--
-- local lazypath = vim.fn.stdpath("data") .. "/lazy/lazy.nvim"
-- if vim.uv.fs_stat(lazypath) then
--   vim.opt.rtp:prepend(lazypath)
--   require("lazy").setup({
--     { "folke/tokyonight.nvim", lazy = false, priority = 1000, config = function() vim.cmd.colorscheme("tokyonight") end },
--     { "kylechui/nvim-surround", event = "VeryLazy", opts = {} },
--     { "folke/flash.nvim", event = "VeryLazy", opts = {} },
--   })
-- end
