vim.api.nvim_create_user_command("Pi", function()
  -- 作業先のリポジトリにある同名の実行ファイルを起動しない。
  local config = vim.uv.fs_realpath(vim.fn.stdpath("config"))
  local root = config and vim.fs.dirname(vim.fs.dirname(config))
  local cli = root and vim.fs.joinpath(root, "target", "release", "cli")
  if not cli or vim.fn.executable(cli) ~= 1 then
    vim.notify("dotfiles で cargo build --release --locked -p cli を実行してください", vim.log.levels.ERROR)
    return
  end

  vim.cmd("enew")
  if vim.fn.jobstart({ cli, "pi", "run" }, { term = true }) > 0 then
    vim.cmd("startinsert")
  end
end, { desc = "ローカル推論用のPiを対話モードで起動" })
