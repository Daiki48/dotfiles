# My Setup

## Font

- [JetBrains Mono](https://www.nerdfonts.com/font-downloads) for Programming
- [BIZ UDPGothic](https://fonts.google.com/specimen/BIZ+UDPGothic) for Japanese

## For Windows setup

```sh
.\setup_windows.ps1
```

## Setup script

### Prerequisites

#### Ubuntu (via WSL)

```sh
wsl.exe --install --no-distribution
```

Reboot PC.

```sh
wsl --install
```

Install [Rust](https://www.rust-lang.org/tools/install):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

```sh
sudo apt install -y build-essential x11-apps wl-clipboard
```

### CLI Reference

This repository ships a Rust CLI under `packages/cli` that handles installation,
version checks, and configuration symlinking for every tool listed below.

```sh
cargo run -- [--distro <ubuntu|fedora>] <command> [command options]
```

- `--distro` is a global flag and defaults to `ubuntu`. Pass `fedora` on Fedora-based systems.
- A few commands ignore `--distro` because they install via curl or npm regardless of the host distro.
- Place `--distro` either before or after the subcommand — both are accepted by clap.

#### Commands

| Command | Description | Honors `--distro` |
|---------|-------------|:-----------------:|
| `pi install`, `pi rollback`, `pi run` | [Pi とローカル LLM の導入・隔離実行、Bitwarden の扱い](docs/pi.ja.md)（Linux x86_64） | no |
| `zsh` | Install zsh (apt on Ubuntu / dnf on Fedora), symlink `.zshrc`, `.zsh/`, `.zprofile`, `.profile`, then run `chsh -s $(which zsh)` to change the default login shell. | yes |
| `neovim --tag <tag>` | Ensure `tree-sitter-cli >= 0.26.1` is installed, build Neovim from source at the given git tag (e.g. `v0.12.2`), and install it via `sudo cmake --install build` (so the build tree stays owned by the user). Also symlinks `~/.config/nvim`. Ubuntu installs Tree-sitter via Cargo; Fedora uses dnf. If Neovim is already installed, its build is skipped. | yes |
| `neovim-update --tag <tag>` | Ensure `tree-sitter-cli >= 0.26.1` is installed, then update an existing Neovim install to the given tag. Runs `git fetch --depth 1` for the tag, `git checkout`, `make distclean`, `make CMAKE_BUILD_TYPE=Release`, then `sudo cmake --install build`. `sudo make install` is avoided because it re-runs the dependency build as root and leaves root-owned files that make the next `make distclean` fail. The tag is verified against the remote before any work begins. | yes |
| `build-nvim-config` | Build the `nvim-config` Rust library with `cargo build --release -p nvim-config` and copy `libnvim_config.so` (Linux) / `libnvim_config.dylib` (macOS) into `~/.config/nvim/lua/`. The file is **copied**, not symlinked, and is not tracked by git (run this command on each machine). The copy is written to a temporary file and renamed over the old one, so running Neovim instances keep the library they loaded; restart them to load the new one. | no |
| `wezterm` | Install the WezTerm nightly build (Fedora: Copr `wezfurlong/wezterm-nightly`; Ubuntu: `wezterm-nightly` from the official APT repository) when `wezterm` is not installed, plus its configured fonts (`JetBrainsMono Nerd Font` and `Noto Sans Mono CJK JP`), then symlink `~/.config/wezterm`. JetBrains Mono is installed under `~/.local/share/fonts`; Noto Sans Mono CJK is installed from the distribution package. | yes |
| `alacritty` | Install Alacritty via apt/dnf and symlink `~/.config/alacritty`. | yes |
| `ghostty` | Install Ghostty. Ubuntu: community installer at `mkasberg/ghostty-ubuntu`. Fedora: `dnf install ghostty`. Symlinks `~/.config/ghostty`. | yes |
| `zellij` | Install Zellij. Ubuntu: `cargo install zellij`. Fedora: `dnf install zellij`. Symlinks `~/.config/zellij`. | yes |
| `tmux` | Install tmux via apt/dnf, clone [TPM](https://github.com/tmux-plugins/tpm) (Tmux Plugin Manager) into `~/.config/tmux/plugins/tpm`, and symlink `~/.config/tmux/tmux.conf`. After setup, press `Ctrl+g` then `I` (capital i) inside tmux to install plugins. | yes |
| `mise [TOOL@VERSION]...` | Install mise from its recommended apt/dnf repository. Optional tool arguments are installed and recorded in the global mise config; with no arguments, only mise itself is installed. Shell activation is provided by the managed `.zshrc`. | yes |
| `claude` | Run after `codex` to reuse the installed helpers and shared instructions. Installs Claude Code when needed, links each skill into `~/.claude/skills` (kept as a real directory so Claude Code's synced skills stay out of this repository) and the agents directory, merges the instruction, attribution, hooks (guard, completion and Japanese reply), `api.github.com` deny rule, the `codex-trash put` allow and `codex-trash empty` ask rules, and auto mode trust entries into existing personal settings, and installs the shared Git global hooks. | no |
| `codex` | Require a trusted Codex CLI at `~/.local/bin/codex`, symlink shared instructions, safety rules, Skills, and the generic disk-cleanup policy, then release-build and atomically install the Rust Git/GitHub hook plus `codex-worktree`, `codex-delivery`, `codex-task`, `codex-trash`, `codex-discussions`, and `runner-storage-cleanup` multi-call helpers. The setup preflights every managed destination before mutation and idempotently migrates local Codex config; it never executes `codex`, `cargo`, or `npm` from `PATH`. Machine-local trust and TUI settings are preserved. | no |
| `clean-disk [--dry-run]` | Inspect configured development roots, remove old inactive rebuildable Rust caches, ask `y/N` before deleting expired trash, and invoke explicitly registered project-owned runner cleanup adapters. Active or technically unverified paths are never overrideable. | no |
| `antigravity` | Run after `codex`. Require an installed Antigravity CLI (`agy`), symlink `~/.gemini/GEMINI.md` and the shared `~/.gemini/AGENTS.md`, register the shared guard in `~/.gemini/config/hooks.json` (other hooks are kept), and install the shared Git global hooks. Refuse conflicting destinations. Run from the normal dotfiles checkout after merging. | no |

#### AI CLI configuration policy

Codex, Claude Code and Antigravity CLI are peers: they read the same working agreement
(`.codex/AGENTS.md`, linked as `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md` and `~/.gemini/AGENTS.md`)
and none of them is a lead or an assistant of another.

Only three rules are enforced by configuration instead of prompts. One Rust guard
(`~/.codex/hooks/block-git-write`, with `--claude` / `--agy` entry points) runs as the
PreToolUse hook of each agent, and Git global hooks under `~/.config/git/hooks` (`core.hooksPath`)
cover every tool that uses local Git:

- GitHub operations use `gh`; HTTP clients calling the GitHub API directly are denied.
- Commit messages, PR/Issue bodies and comments must not contain AI signatures, "generated with"
  notes or session links (also checked by the `commit-msg` hook for humans and other tools).
- Shared history is protected: direct pushes to `main`/`master`/the default branch, force pushes
  without `--force-with-lease`, remote ref deletion, `--no-verify` and `core.hooksPath` overrides,
  releases, repository settings, secrets and manual workflow runs are denied. A repository can
  opt in single read-only workflows for agents by listing their file names in
  `.github/agent-dispatchable-workflows` on its `main` branch; only
  `gh workflow run <file> --ref main --repo <owner>/<repo>` without inputs, environment prefixes or
  wrappers is then allowed. The list is read from that repository's remote `main`, not the working
  tree, and pull requests that change the list must be merged by a human. `gh pr merge` is allowed only when every PR check has passed. Humans can bypass the `pre-push` hook with
  `git push --no-verify` when they really need to push a protected branch.

Everything else, including rebase, merge, cherry-pick, stash, conflict resolution and chained
commands, is left to each agent's own safety model (Claude Code auto mode, Codex auto-review,
Antigravity auto mode). Private repositories on GitHub Free cannot use Rulesets, so these local
checks are operational guards, not a sandbox: GitHub integrations of desktop apps and programs
that bypass the hooks are outside their reach. Every standard client-side hook name in
`~/.config/git/hooks` is a symlink to one dispatcher, so a repository's own `.git/hooks/<name>`
(pre-commit, post-checkout, Git LFS hooks and so on) still runs with the same arguments and stdin.
`reference-transaction` and `post-index-change` are not forwarded because they run on every ref or
index update. Repositories that set their own `core.hooksPath` (for example husky) are covered only
by the agent hooks.

Claude Code also gets `block-git-write --claude-language` for its Japanese replies. Long sessions
tended to switch to English after context compaction, because the summary is written in English.
The hook asks the compaction summary (`PreCompact`) to keep the language rule, re-adds the rule
right after compaction (`SessionStart` with the `compact` matcher), and sends a final reply back once
for a Japanese rewrite when its prose, outside code and URLs, is mostly English (`Stop`). Progress
messages in the middle of a turn are not checked.

Git and GitHub write operations seen by the agent hooks are appended to
`~/.local/state/agent-ops/operations.log` (mode 0600, rotated at 10 MiB to `operations.log.1`) with
the time, agent, decision, repository, branch and the command. Message bodies, titles, headers,
environment assignments and secret-like values are redacted. The log stays outside every
repository and is never published.

Parallel work uses git worktrees. The managed `codex-worktree` command is still available
for creation, recovery and cleanup, but each tool's own worktree support works too. See
[Codex worktree運用ガイド](docs/codex-worktrees.ja.md) for the managed lifecycle.

複数Issueの並列開発には[`codex-task`](docs/codex-tasks.ja.md)を使えます。FedoraとWSL2 Ubuntuの各hostで
taskを保持し、共通Rust処理がworker・CI待機・統合順序を管理します。`parallel-development` Skillが
自然な依頼を登録・起動・状況確認へつなぎます。OSタイマーは不要で、OS停止後の自動起動adapterは任意です。
workerの実行役はtaskごとに`--executor codex|claude|antigravity`で選べ（既定は`codex`）、どのエージェントの
sessionからでも登録・再開できます。

`cargo run -- clean-disk` scans the configured development roots and the managed Codex worktree
root once. Old inactive rebuildable Rust caches are removed automatically, expired trash requires `y/N`, and
paths used by a live process are never offered as an override. Project-owned runner cleanup is
connected through validated local manifests; see [disk cleanup運用ガイド](docs/clean-disk.ja.md).
共有の開発scan rootsは空です。ホスト固有値は`~/.config/clean-disk.local.json`へ保存し、共有設定の
更新・main同期より前に現在の有効値を移行してください。setupはこのlocal fileを変更しません。

Zshの共有rcは`HOME`が現在accountのhomeと一致することを確認します。任意のSDK pathや環境変数は
`~/.zshrc.local`へ追加できます（Gitのignore対象、setupの配布対象外）。現在user所有、group/world
writableでない、symlinkでない単一hard linkの通常fileだけを読みます。`chmod 600 ~/.zshrc.local`を推奨します。
読込みは共有PATH設定後・mise有効化前なので、mise管理toolの優先順位を維持します。

Codex uses a single `codex-autonomous` permission profile with auto-review. Its execpolicy rules
(`.codex/rules/default.rules`) only forbid force pushes without a lease, remote ref deletion and
bulk pushes, and ask before `git reset --hard`, `git clean` and file deletion. Codex setup
explicitly enables persisted goals/automatic continuation and disables the under-development
rollout budget tracker because its shared token limit stops turns at exhaustion.

The managed Stop hook no longer prevents a session from ending; it only records task hand-offs so
an unfinished task can be resumed with the same Task ID. `codex-delivery` receipts and gates are
optional tools: agents may merge with `gh pr merge` after checks pass. Instead of `rm`, agents
move files with `codex-trash put --reason <reason> <path>...` without waiting for confirmation:
paths inside a repository go to its main checkout's `.codex-trash/` (ignored through
`info/exclude`), other paths to `$XDG_DATA_HOME/codex-trash/`. `codex-trash list` shows what was
moved and `codex-trash restore <id>` puts it back. Only the user runs
`codex-trash empty --yes (--all | <id>...)`, which is the physical deletion. Git metadata, bare
repositories, and directories containing worktrees or submodules are refused.

New delivery receipts do not require machine-audit comments on a PR. Codex must not post schema
JSON, fingerprint chains, digests, or internal round logs to Issues or PRs; only human-readable
summaries, decisions, verification results, and residual risks belong there. Legacy receipt v5 can
still read its existing comment chain so an already-running task is not stranded.

The repository declares a required `required-ci` GitHub Actions job and the intended remote
`main` Ruleset in `.github/rulesets/main.json`. The declaration does not prove that the remote
Ruleset is active; apply it with explicit approval and verify its readback. See
[GitHub CI・Ruleset運用ガイド](docs/github-guardrails.ja.md) for the check mapping, application,
verification, and rollback procedure.

`codex-delivery` defaults to the live Ruleset gate. When workflow YAML exists, it validates the
GitHub Actions checks actually configured for the fixed head instead of imposing a repository-wide
job name. Each workflow's `runs-on` selects GitHub-hosted or self-hosted execution. A GitHub Free
private repository may explicitly use `--gate-mode github-free-private` while retaining the live
repository identity and fixed-head checks.

The explicit, single-delivery `--gate-mode emergency-ci` records a user-approved CI infrastructure exception,
fixed head/base, local tests/build, independent review, and exact waived CI identities/states. It preserves normal
defaults and GitHub protections. See the [emergency delivery guide](docs/codex-delivery.ja.md#ci基盤障害時の継続委任).

When neither the live PR base nor the fixed head contains `.github/workflows/*.yml|*.yaml`,
`--gate-mode local-validation` uses the fixed-head local format, lint, type, test, and build evidence
that applies to the product. Missing CI alone does not require human approval. If GitHub Actions
checks nevertheless exist for the fixed head, they must all be completed with a successful
conclusion. This mode is never a fallback for a failed, pending, or unavailable runner. The legacy
`github-free-private-local` mode remains supported for existing receipts.

明示承認した`github-free-private-local`は、baseと固定headの全workflowがタグpush専用である構成も扱います。
通常のCI必須gateは維持し、不明なYAMLやPR CIをlocal検証へ切り替えません。登録済みの使い捨てartifact内に作成したGit fixtureは
所有情報と使用状況を検証して回収します。汎用cacheのGit repository、外部symlink先、source、別taskは引き続き保護します。

For a change, build, or fix request, each agent autonomously investigates, implements, and
verifies the requested scope, then commits, opens a PR, waits for the checks, merges with
`gh pr merge`, syncs `main`, and removes its worktree. low/mediumの変更はself-review、highは固定head SHAの
独立reviewを1つ行います。riskだけで確認待ちにせず、product decision、追加権限、費用、不可逆性、
重大な残存リスク受容だけをDaikiへ確認します。release、protected-branch push、任意削除、material
scope expansionは引き続き手動です。固定SHAのreceiptやlive gateを残したい場合は、任意で
[`codex-delivery`](docs/codex-delivery.ja.md)を使えます。

`~/.codex/AGENTS.md`, `~/.codex/rules/default.rules`,
`~/.agents/skills`, and `~/.codex/agents` are symlinked from this repository.

dotfiles自身を公開リポジトリとして扱うルールは、rootの[`AGENTS.md`](AGENTS.md)に置きます。
これはdotfilesとそのworktree限定で、homeへ配布する`.codex/AGENTS.md`とは別です。
更新を取り込んだcheckoutで新規Codexセッションを開始すると読み込まれます。既存セッションや
更新前のworktreeでは最新のファイルを明示的に確認してください。これは公開前の確認を義務づける
指示であり、任意の機密情報の完全検出を保証するものではありません。
[OpenAI公式の読み込み仕様](https://learn.chatgpt.com/docs/agent-configuration/agents-md)を参照してください。

Small, preselected excerpts prefer the local gpt-oss:20b helper for identifier-based extraction
or a one-sentence explanation. Larger contexts and cross-file reasoning go directly to Luna
xhigh, which also handles fallback and scoped independent review. The main agent owns
requirements, implementation, integration, and acceptance. The helper sends only the excerpt
to local llama-server; The local model receives no shell tools or Codex conversation history.
See [ローカルgpt-oss運用](docs/codex-local-model.ja.md) for limits, setup, and validation.
Subagents inherit the parent runtime permissions, so role-local sandbox settings are not treated
as a security boundary. The single-writer contract and explicit no-mutation instructions are the
operational controls against delegated writes, not hard sandbox enforcement. Automated tests,
lint, type checks, and builds provide exhaustive mechanical
assurance; review stays focused on the fixed diff, affected paths, risk boundaries, and gaps that
automation cannot prove.
`~/.codex/config.toml` remains local because it contains machine-specific
project trust, hook trust, and TUI state. `cargo run -- codex` backs up the local config
before migrating the shared top-level settings. If an older setup left `config.toml` as a
symlink, setup archives the link and writes a regular local config without modifying the
link target. A legacy profile config is backed up; deprecated profile selectors and
tables are removed while shared settings are merged without discarding project trust,
hook trust, TUI state, custom agents, or legacy `writable_roots`. Legacy home-relative roots use
the verified account home even when `CODEX_HOME` is elsewhere, while working-directory-relative
roots are normalized to absolute paths. Existing regular or inline root tables are preserved, and
equivalent inline, quoted, or dotted permission forms are normalized before the managed profile is
replaced. Home-relative, working-directory-relative, trailing-separator, and existing symlink root
forms share the same path normalization. Explicit managed-profile values take precedence over
conflicting legacy roots, while equivalent conflicting profile values and invalid container or
value types fail closed. Retired teacher/autonomous profile files are
renamed to timestamped backups instead of being deleted.

After the first install or an update of the safety hook, restart Codex and use `/hooks` to
trust the displayed hook when Codex requests it. This is a one-time local trust decision;
the hook is not active until it is trusted.

Authentication, session history, pairing information, local databases, and credentials
must remain outside this public repository. Diff review is required before external writes.

#### Antigravity CLI

Antigravity CLI本体は[公式手順](https://antigravity.google/docs/getting-started?tab=cli)で
導入し、`agy --version`を確認してください。統合後の通常のdotfiles checkout直下で
`cargo run -- antigravity`を実行すると、グローバルルールだけをリンクします。
既存の異なるファイルやsymlinkは保持し、エラーで停止します。

[公式Rules](https://antigravity.google/docs/rules/)に従い、`~/.gemini/GEMINI.md`を使います。
このファイル名はAntigravityでも正式対応しています。内容は、一次情報による確認、
事実・推論・未確認事項の区別、出典と作業結果を作らないことに絞っています。
調査・実装は依頼の範囲で自律的に進めます。教師モードやGit操作の一律禁止はありません。
指示文はハルシネーションを完全に防ぐ仕組みではありません。

旧Gemini CLIのモデル指定、Policy Engine、npm導入処理と、同CLIに依存するClaude用skillは
廃止しました。Antigravityの[CLI設定](https://antigravity.google/docs/settings?tab=cli)は
`~/.gemini/antigravity-cli/settings.json`に保存されますが、dotfilesでは管理しません。
モデル、認証、権限、履歴はローカルに保持し、新しい`agy`セッションでルールを読み込みます。

#### Examples

##### Ubuntu

```sh
cargo run -- zsh
cargo run -- neovim --tag v0.12.2
cargo run -- neovim-update --tag v0.12.2
cargo run -- build-nvim-config
cargo run -- tmux
cargo run -- claude
cargo run -- codex
cargo run -- antigravity
```

`codex`の初回セットアップまたは更新後は、managed設定と2つのhelperを反映するため
Codexを再起動してください。

##### Fedora

```sh
cargo run -- --distro fedora zsh
cargo run -- --distro fedora neovim --tag v0.12.2
cargo run -- --distro fedora neovim-update --tag v0.12.2
cargo run -- --distro fedora wezterm
cargo run -- --distro fedora tmux
cargo run -- --distro fedora mise
cargo run -- --distro fedora mise node@lts python@latest deno@latest
```

The first mise example installs only mise. The second also installs Node.js,
Python, and Deno as user-wide defaults. For project-specific versions, run
`mise use node@lts python@latest deno@latest` in the project directory instead.

After running the `zsh` command, restart your terminal and verify the shell:

```sh
echo $SHELL
```

It should print `/usr/bin/zsh` (or `/bin/zsh`).

### .skk

[CorvusSKK](https://nathancorvussolis.github.io/)

```sh
winget install -h corvusskk -s winget
```

Dictionary.

```shell
git clone https://github.com/Daiki48/skk.git
```

Config for CorvusSKK.

[CorvusSKK config](https://github.com/Daiki48/dotfiles/blob/main/docs/corvusskk.ja.md)

## Setup Documentation

- [skk](https://github.com/Daiki48/dotfiles/blob/main/docs/setup-skk.md)
- [skkeleton](https://github.com/Daiki48/dotfiles/blob/main/docs/setup-skkeleton.md)
- [docker](https://github.com/Daiki48/dotfiles/blob/main/docs/setup-docker.md)
- [Codex worktree運用](docs/codex-worktrees.ja.md)
- [Codex delivery運用](docs/codex-delivery.ja.md)
- [GitHub Actions artifact容量管理と復旧](docs/codex-actions-artifacts.ja.md)
- [Codex guardrailのRust実装](docs/codex-rust-guardrails.ja.md)
- [disk cleanup運用](docs/clean-disk.ja.md)
- [動画制作環境の導入手順](docs/video-production.ja.md)
- [外出先からデスクトップの作業画面を引き継ぐ](docs/remote-dev-session.ja.md)
