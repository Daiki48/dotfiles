-- yankをOSC 52で「今この画面を見ている端末」のクリップボードへ送る。
-- デスクトップのtmuxへThinkPadからattachしている場合もThinkPad側へ届く。
-- 貼り付け（p）はOSC 52の読み取りに頼らない（WezTermが非対応のため）。
-- Waylandが使えればwl-paste、使えなければNeovim内で最後にyankした内容を返す。
-- 端末側でコピーした内容はWezTermの貼り付け（Ctrl+V）で入れる。

-- WSLはnvim_config（Rust側）のwl-clipboard設定を使う
if vim.fn.has("wsl") == 1 then
  return
end

local osc52 = require("vim.ui.clipboard.osc52")

local function has_wayland()
  return vim.env.WAYLAND_DISPLAY ~= nil
    and vim.env.WAYLAND_DISPLAY ~= ""
    and vim.fn.executable("wl-copy") == 1
    and vim.fn.executable("wl-paste") == 1
end

local cache = {}

local function copy(reg)
  local osc52_copy = osc52.copy(reg)
  return function(lines, regtype)
    cache[reg] = { lines, regtype }
    osc52_copy(lines)
    -- ローカルのクリップボードにも入れておき、pでyank直後の内容を貼れるようにする
    if has_wayland() then
      local args = { "wl-copy", "--type", "text/plain" }
      if reg == "*" then
        table.insert(args, 2, "--primary")
      end
      pcall(vim.system, args, { stdin = table.concat(lines, "\n") })
    end
  end
end

local function paste(reg)
  return function()
    if has_wayland() then
      local args = { "wl-paste", "--no-newline" }
      if reg == "*" then
        table.insert(args, 2, "--primary")
      end
      local ok, obj = pcall(function()
        return vim.system(args, { text = true }):wait(1000)
      end)
      if ok and obj.code == 0 then
        local text = obj.stdout:gsub("\r", "")
        return vim.split(text, "\n", { plain = true })
      end
    end
    return cache[reg] or {}
  end
end

vim.g.clipboard = {
  name = "osc52 + wayland",
  copy = { ["+"] = copy("+"), ["*"] = copy("*") },
  paste = { ["+"] = paste("+"), ["*"] = paste("*") },
}
