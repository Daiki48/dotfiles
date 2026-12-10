local lang = "rust_with_rstml"

-- parser が入っているときだけ rust を rust_with_rstml で扱う。
-- parser が無いまま登録すると、rust の treesitter が起動できなくなる。
local function use_rstml()
  -- parser が無いとき language.add は例外ではなく nil を返す
  local ok, loaded = pcall(vim.treesitter.language.add, lang)
  if not (ok and loaded) then
    return false
  end

  require("tree-sitter-rstml").setup()
  return true
end

-- 開いている rust バッファの treesitter を rust_with_rstml で起動し直す
local function restart_rust_buffers()
  for _, buf in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(buf) and vim.bo[buf].filetype == "rust" then
      pcall(vim.treesitter.stop, buf)
      pcall(vim.treesitter.start, buf)
    end
  end
end

return {
  "rayliwell/tree-sitter-rstml",
  dependencies = { "nvim-treesitter/nvim-treesitter" },
  -- build の時点では plugin/ が読まれておらず、parser の定義が未登録のため先に登録する。
  -- :TSInstall は完了を待たずに戻るため、install を待つ。
  build = function()
    require("tree-sitter-rstml").init()
    require("nvim-treesitter").install({ lang }):wait(300000)
  end,
  ft = "rust",
  config = function()
    if use_rstml() then
      return
    end

    -- build で入らなかった環境でも、初回に入れてから切り替える
    require("nvim-treesitter").install({ lang }):await(function(err)
      vim.schedule(function()
        if err == nil and use_rstml() then
          restart_rust_buffers()
        end
      end)
    end)
  end,
}
