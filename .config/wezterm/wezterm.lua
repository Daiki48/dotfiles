local wezterm = require("wezterm")
local config = {}

-- デスクトップのtmuxへつなぐときのSSHホスト（~/.ssh/configのHost名）
local remote_host = "daiki-desktop"
-- デスクトップ接続のタブ名に付ける接頭辞
local remote_prefix = "desktop:"

-- デスクトップのtmuxで任意のコマンドを実行するssh引数を作る
-- ssh経由のコマンドにはログイン時のLANGが渡らず、tmuxが端末をUTF-8非対応と判定して
-- 日本語を_に置き換えるため、-uでUTF-8出力を指定する
local function remote_tmux(...)
	return { "ssh", "-t", remote_host, "tmux", "-u", ... }
end

-- デスクトップのtmux mainセッションへattachするコマンド（なければ作成）
local remote_main = remote_tmux("new-session", "-A", "-s", "main")

-- sshはリモートのshellへ引数を連結して渡すため、セッション名を単一引用符で囲む
local function shell_quote(s)
	return "'" .. s:gsub("'", "'\\''") .. "'"
end

-- タブの中身がデスクトップへのssh接続かどうか
local function is_remote_process(name)
	return name ~= nil and name:match("([^/\\]+)$") == "ssh"
end

-- デスクトップのtmuxセッション名の一覧を取得する（取得できなければnil）
-- 裏で実行するため入力を求めないBatchModeで問い合わせる
local function remote_sessions()
	local ok, stdout = wezterm.run_child_process({
		"ssh",
		"-o",
		"BatchMode=yes",
		"-o",
		"ConnectTimeout=5",
		remote_host,
		"tmux",
		"list-sessions",
		"-F",
		"'#{session_name}'",
	})
	if not ok then
		return nil
	end
	local names = {}
	for line in stdout:gmatch("[^\r\n]+") do
		table.insert(names, line)
	end
	if #names == 0 then
		return nil
	end
	return names
end

local function spawn_tab(window, pane, args)
	window:perform_action(wezterm.action.SpawnCommandInNewTab({ args = args }), pane)
end

if wezterm.config_builder then
	config = wezterm.config_builder()
end

config.color_scheme = "GitHub Dark"
config.window_padding = {
	left = 0,
	right = 0,
	top = 0,
	bottom = 0,
}
config.window_background_opacity = 0.9
config.use_ime = true
config.ime_preedit_rendering = "Builtin"
config.initial_cols = 140
config.initial_rows = 30
config.keys = {
	{
		key = "c",
		mods = "CTRL",
		action = wezterm.action_callback(function(window, pane)
			local has_selection = window:get_selection_text_for_pane(pane) ~= ""
			if has_selection then
				window:perform_action(wezterm.action.CopyTo("ClipboardAndPrimarySelection"), pane)
				window:perform_action(wezterm.action.ClearSelection, pane)
			else
				window:perform_action(wezterm.action.SendKey({ key = "c", mods = "CTRL" }), pane)
			end
		end),
	},
	{ key = "v", mods = "CTRL", action = wezterm.action.PasteFrom("Clipboard") },
	-- Ctrl+Shift+T: 新規タブで新しいtmuxセッションを起動
	-- デスクトップ接続のタブで押したときはデスクトップに新しいセッションを作る
	{
		key = "t",
		mods = "CTRL|SHIFT",
		action = wezterm.action_callback(function(window, pane)
			if is_remote_process(pane:get_foreground_process_name()) then
				spawn_tab(window, pane, remote_tmux("new-session"))
			else
				spawn_tab(window, pane, { "tmux", "new-session" })
			end
		end),
	},
	-- Ctrl+Shift+D: デスクトップのtmuxセッションを1つずつ新規タブで開く
	-- 一覧を取得できなければmainだけを開く（なければ作成）
	-- タブを閉じてもデスクトップ側のセッションは残る
	{
		key = "d",
		mods = "CTRL|SHIFT",
		action = wezterm.action_callback(function(window, pane)
			local names = remote_sessions()
			if names == nil then
				spawn_tab(window, pane, remote_main)
				return
			end
			for _, name in ipairs(names) do
				spawn_tab(window, pane, remote_tmux("attach-session", "-t", shell_quote("=" .. name)))
			end
		end),
	},
}

-- タブ名: tmuxが通知するセッション名を表示し、デスクトップ接続のタブには接頭辞を付ける
wezterm.on("format-tab-title", function(tab)
	local title = tab.tab_title
	if title == nil or title == "" then
		title = tab.active_pane.title
	end
	if is_remote_process(tab.active_pane.foreground_process_name) then
		title = remote_prefix .. title
	end
	-- 既定の表示と同じくタブ番号を先頭に付ける
	return " " .. (tab.tab_index + 1) .. ": " .. title .. " "
end)

-- Ghosttyと同じフォント構成
config.font = wezterm.font_with_fallback({
	{ family = "JetBrainsMono Nerd Font", weight = "Medium" },
	{ family = "Noto Sans Mono CJK JP" },
})

config.font_size = 10

-- Font problem
-- No fonts contain glyphs for these codepoints: \u{e6b4}.
-- Placeholder glyphs are being displayed instead.
-- You may wish to install additional fonts, or adjust
-- your configuration so that it can find them.
config.warn_about_missing_glyphs = false

config.set_environment_variables = {
	LANG = "ja_JP.UTF-8",
	LC_ALL = "ja_JP.UTF-8",
}

-- tmux自動起動: mainセッションにアタッチ（存在しなければ作成）
config.default_prog = { "tmux", "new-session", "-A", "-s", "main" }

-- ランチメニュー: 名前付きtmuxセッションをすぐ起動可能
config.launch_menu = {
	{
		label = "tmux: main",
		args = { "tmux", "new-session", "-A", "-s", "main" },
	},
	{
		label = "tmux: code (コーディング)",
		args = { "tmux", "new-session", "-A", "-s", "code" },
	},
	{
		label = "tmux: test (テスト)",
		args = { "tmux", "new-session", "-A", "-s", "test" },
	},
	{
		label = "tmux: 新規セッション",
		args = { "tmux", "new-session" },
	},
	{
		label = "デスクトップ: tmux main",
		args = remote_main,
	},
}

return config
