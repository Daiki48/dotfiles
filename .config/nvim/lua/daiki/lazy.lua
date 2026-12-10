local lazypath = vim.fn.stdpath("data") .. "/lazy/lazy.nvim"
if not vim.uv.fs_stat(lazypath) then
  vim.fn.system({
    "git",
    "clone",
    "--filter=blob:none",
    "https://github.com/folke/lazy.nvim.git",
    "--branch=stable", -- latest stable release
    lazypath,
  })
end
vim.opt.rtp:prepend(lazypath)

local plugins = require("plugins")

local opts = {
  defaults = {
    lazy = true,
  },
  performance = {
    cache = {
      enabled = true,
    },
  },
  dev = {
    path = "/media/develop/neovim-plugin/",
  },
  -- luarocks が必要なプラグインは無い。有効のままだと、使わない hererocks が
  -- 未導入として :checkhealth lazy でエラーになる。
  rocks = {
    enabled = false,
  },
}

require("lazy").setup(plugins, opts)
