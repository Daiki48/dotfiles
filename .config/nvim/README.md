# Neovim setup

Need setup for LSP.

## LSP

Install the respective language servers.

### Installing a language server using `npm`

- [typescript-language-server](https://github.com/typescript-language-server/)
  - [npm](https://github.com/typescript-language-server/typescript-language-server?tab=readme-ov-file#installing): `npm install -g typescript-language-server typescript`
- [html](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#html)
  - npm: `npm i -g vscode-langservers-extracted`
- [css](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#cssls)
  - npm: `npm i -g vscode-langservers-extracted`
- [svelte](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#svelte)
  - npm: `npm install -g svelte-language-server`
- [tailwindcss](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#tailwindcss)
  - npm: `npm install -g @tailwindcss/language-server`
- [json](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#jsonls)
  - npm: `npm install -g vscode-langservers-extracted`

```sh
npm install -g prettier typescript typescript-language-server svelte-language-server @tailwindcss/language-server vscode-langservers-extracted
```

### Installing a language server using `scoop`

- [lua-language-server](https://luals.github.io/#neovim-install)
  - [Scoop](https://scoop.sh): `scoop install lua-language-server`

```sh
scoop install lua-language-server
```

#### Using lua-language-server in Ubuntu

For Ubuntu, build the `lua-language-server` source code.  
See: https://luals.github.io/wiki/build/

```sh
sudo apt install ninja-build
```

Make `lsp` directory in root `~`.

```sh
cd
mkdir lsp
```

Clone from GitHub

```sh
git clone https://github.com/LuaLS/lua-language-server
```

Change directory.

```sh
cd lua-language-server
```

Start building.

```sh
./make.sh
```

Add `$PATH` in `.zshrc`.  

```sh
export PATH="$PATH:$HOME/lsp/lua-language-server/bin"
```

### Installing a language server using `cargo`

- [taplo](https://github.com/neovim/nvim-lspconfig/blob/master/doc/configs.md#taplo)
  - cargo: `cargo install --features lsp --locked taplo-cli`

```sh
cargo install --features lsp --locked taplo-cli
```

### Installing a language server using `rustup`

- [rust-analyzer](https://rust-analyzer.github.io/)
  - [rustup](https://rust-analyzer.github.io/book/rust_analyzer_binary.html#rustup): `rustup component add rust-analyzer`

```sh
rustup component add rust-analyzer
```

## Arch Linux

Enable the clipboard.

### Install wl-clipboard

```shell
$ sudo pacman -S wl-clipboard
```

### init.lua

```lua
vim.o.clipboard = 'unnamedplus'
```

### ローカル推論でCodexを使う

`:CodexLocal` はシェルと同じ `codex-local` を起動する。
`.codex/bin/codex-local` を PATH に置き、`~/.config/codex-local/config.toml` に
`model` とローカルサーバーを指す `[model_providers.local]` を設定する。
モデル本体・接続先・モデル一覧は端末側で管理する。
通常の `:Codex` と設定や履歴を分けるため、必要な共通規約も専用の
`CODEX_HOME` で参照できるようにする。外部通信を遮断する機能はない。

### Pi でローカルモデルと対話する

[Pi の導入と非公開設定](../../docs/pi.ja.md)を済ませ、信頼できる Git リポジトリで
`:Pi` を実行する。`:Codex` と同様に現在のウィンドウで端末が開き、すぐ入力できる。
Neovim の作業ディレクトリを起点に `cli pi run --dialog` を起動する。
初回は HEAD から専用 worktree を作り、次回は同じ HEAD で前回の作業場と会話の抜粋を復元する。
元の checkout の未コミット変更は取り込まない。
入力欄は会話の直後に続く。過去の出力は端末モードで `Ctrl-\` の後に `Ctrl-N` を押し、
`Ctrl-U` や `gg` で遡る。`G` で末尾へ戻り、`i` で入力を再開する。
端末のスクロール履歴は無保存モードでもバッファに残る。

- Pi の入力欄で `/resume` を実行し、番号と Enter で以前の対話と作業場に戻る。空の Enter でキャンセルする。
- `:PiNew` は履歴を残したまま新しく始める。`:PiPrivate` は履歴を読み書きしない。
- `:PiForget` は現在のプロジェクトの全対話履歴を空にする。どのモードでも作業ファイルは残る。

履歴は最終使用から 7 日、最大 9 件。会話の一部をローカルに平文で保存するため、秘密は入力しない。
[保存範囲と復元の制限](../../docs/pi.ja.md#neovim-で対話を続ける)を参照。
