Snacks = Snacks

return {
  "folke/snacks.nvim",
  priority = 1000,
  lazy = false,
  opts = {
    dashboard = {
      enabled = true,
      preset = {
        -- 「Find File」などのキーは、nvim-configのファインダー（`:Finder`）で開く。
        pick = function(cmd, opts)
          local name = ({ files = "files", live_grep = "grep", oldfiles = "recent" })[cmd]
          if cmd == "files" and opts and opts.cwd == vim.fn.stdpath("config") then
            name = "dotfiles"
          end
          assert(name, "unknown picker: " .. tostring(cmd))
          vim.cmd("Finder " .. name)
        end,
        header = [[
 ██╗  ██╗  █████╗  ██████╗  ██████╗  ██╗   ██╗     ██╗  ██╗  █████╗   ██████╗ ██╗  ██╗ ██╗ ███╗   ██╗  ██████╗
 ██║  ██║ ██╔══██╗ ██╔══██╗ ██╔══██╗ ╚██╗ ██╔╝     ██║  ██║ ██╔══██╗ ██╔════╝ ██║ ██╔╝ ██║ ████╗  ██║ ██╔════╝
 ███████║ ███████║ ██████╔╝ ██████╔╝  ╚████╔╝      ███████║ ███████║ ██║      █████╔╝  ██║ ██╔██╗ ██║ ██║  ███╗
 ██╔══██║ ██╔══██║ ██╔═══╝  ██╔═══╝    ╚██╔╝       ██╔══██║ ██╔══██║ ██║      ██╔═██╗  ██║ ██║╚██╗██║ ██║   ██║
 ██║  ██║ ██║  ██║ ██║      ██║         ██║        ██║  ██║ ██║  ██║ ╚██████╗ ██║  ██╗ ██║ ██║ ╚████║ ╚██████╔╝
 ╚═╝  ╚═╝ ╚═╝  ╚═╝ ╚═╝      ╚═╝         ╚═╝        ╚═╝  ╚═╝ ╚═╝  ╚═╝  ╚═════╝ ╚═╝  ╚═╝ ╚═╝ ╚═╝  ╚═══╝  ╚═════╝]],
      },
    },
    bigfile = { enabled = true },
    notifier = { enabled = true },
    quickfile = { enabled = true },
    statuscolumn = { enabled = true },
    words = { enabled = true },
    scroll = { enabled = false },
    styles = {
      notification = {
        wo = { wrap = true },
      },
    },
    win = {
      -- input window
      input = {
        keys = {
          -- ["<Esc>"] = { "close", mode = { "n", "i" } },
          -- ["<S-k>"] = { "preview_scroll_up", mode = { "i", "n" } },
          -- ["<S-j>"] = { "preview_scroll_down", mode = { "i", "n" } },
          -- ["<C-k>"] = { "list_scroll_up", mode = { "i", "n" } },
          -- ["<C-j>"] = { "list_scroll_down", mode = { "i", "n" } },
        },
      },
    },
  },
  keys = {
    {
      ";sn",
      function()
        require("daiki.snippet_help").show()
      end,
      desc = "snippets help",
    },
  },
}
