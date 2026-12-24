local function launch(args)
  -- 作業先のリポジトリにある同名の実行ファイルを起動しない。
  local config = vim.uv.fs_realpath(vim.fn.stdpath("config"))
  local root = config and vim.fs.dirname(vim.fs.dirname(config))
  local cli = root and vim.fs.joinpath(root, "target", "release", "cli")
  if not cli or vim.fn.executable(cli) ~= 1 then
    vim.notify("dotfiles で cargo build --release --locked -p cli を実行してください", vim.log.levels.ERROR)
    return
  end

  local cwd = vim.fn.getcwd()
  local command = vim.list_extend({ cli, "pi" }, args)
  if args[1] == "forget-dialog" then
    local result = vim.system(command, { text = true, cwd = cwd }):wait()
    if result.code == 0 then
      vim.notify("Pi の対話履歴を消去しました。作業場は残ります")
    else
      vim.notify(result.stderr, vim.log.levels.ERROR)
    end
    return
  end

  vim.cmd("enew")
  if vim.fn.jobstart(command, { term = true, cwd = cwd }) > 0 then
    vim.cmd("startinsert")
  end
end

local function register(name, args, desc)
  vim.api.nvim_create_user_command(name, function()
    launch(args)
  end, { desc = desc })
end

register("Pi", { "run", "--dialog" }, "現在のプロジェクトの対話を自動保存・復元")
register("PiNew", { "run", "--new-dialog" }, "履歴を残して新規開始")
register("PiPrivate", { "run" }, "対話履歴を読み書きせず新規開始")
register("PiForget", { "forget-dialog" }, "現在のプロジェクトの対話履歴を消去")
