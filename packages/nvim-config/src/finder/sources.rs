//! 各pickerの候補の集め方。Neovimの状態（カーソル下の単語、今のbufferなど）は、
//! ファインダーのwindowを開く前にメインスレッドで読む。重い処理は別スレッドへ渡す。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::nvim::{Buffer, Error, Result, Value, api, call_function, dict};

use super::files;
use super::git;
use super::github::{self, Topic};
use super::grep::{self, Found, Mode};
use super::item::{Action, Item, display_path, git_root, tilde};
use super::lsp;

/// grepで集める件数の上限。
const GREP_MAX: usize = 1000;
/// カーソル下の単語のgrepで集める件数の上限（集めた後に絞り込む）。
const GREP_WORD_MAX: usize = 10_000;
/// smartで、開いているbuffer・最近のファイルに足すスコア。
const BUFFER_BONUS: u32 = 32;
const RECENT_BONUS: u32 = 16;

/// 入力のたびに呼ぶ検索。`None`は中断。
pub type LiveSearch = Arc<dyn Fn(&str, &dyn Fn() -> bool) -> Option<Found> + Send + Sync>;

/// 入力のたびにNeovimの中（LSPなど）へ問い合わせる検索。引数はsessionのid・絞り込みの世代・
/// 入力。結果は`finder::deliver`へ非同期に届く。
pub type Remote = Rc<dyn Fn(u64, u64, &str)>;

/// git系pickerの候補の集め方（rootとcwdとhomeから）。
type GitCollect = fn(&Path, &Path, Option<&Path>) -> Vec<Item>;

/// 候補の集め方。
pub enum Gather {
    /// もう集めた。
    Ready(Vec<Item>),
    /// 別スレッドで集める。
    Background(Box<dyn FnOnce() -> Vec<Item> + Send>),
    /// 入力のたびに集め直す。並び順は検索の順で、あいまいな絞り込みはしない。
    Live(LiveSearch),
    /// 入力のたびにNeovimの中で問い合わせる。並び順は問い合わせの順。
    Remote(Remote),
}

pub struct Picker {
    pub title: String,
    pub gather: Gather,
    /// `vim.ui.select`の呼び出しの番号。選ばずに閉じたことを返すために使う。
    pub choice: Option<i64>,
}

/// pickerの種類。`:Finder {name}`の名前と対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Files,
    Smart,
    Recent,
    Buffers,
    Dotfiles,
    Projects,
    Grep,
    GrepWord,
    CommandHistory,
    SearchHistory,
    Quickfix,
    Colorschemes,
    GitFiles,
    GitStatus,
    GitDiff,
    GitLog,
    GitLogFile,
    GitBranches,
    LspDefinitions,
    LspDeclarations,
    LspReferences,
    LspImplementations,
    LspTypeDefinitions,
    LspSymbols,
    LspWorkspaceSymbols,
    GithubIssues,
    GithubPrs,
    GithubDiscussions,
}

impl Kind {
    pub const ALL: [Kind; 28] = [
        Kind::Files,
        Kind::Smart,
        Kind::Recent,
        Kind::Buffers,
        Kind::Dotfiles,
        Kind::Projects,
        Kind::Grep,
        Kind::GrepWord,
        Kind::CommandHistory,
        Kind::SearchHistory,
        Kind::Quickfix,
        Kind::Colorschemes,
        Kind::GitFiles,
        Kind::GitStatus,
        Kind::GitDiff,
        Kind::GitLog,
        Kind::GitLogFile,
        Kind::GitBranches,
        Kind::LspDefinitions,
        Kind::LspDeclarations,
        Kind::LspReferences,
        Kind::LspImplementations,
        Kind::LspTypeDefinitions,
        Kind::LspSymbols,
        Kind::LspWorkspaceSymbols,
        Kind::GithubIssues,
        Kind::GithubPrs,
        Kind::GithubDiscussions,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Files => "files",
            Kind::Smart => "smart",
            Kind::Recent => "recent",
            Kind::Buffers => "buffers",
            Kind::Dotfiles => "dotfiles",
            Kind::Projects => "projects",
            Kind::Grep => "grep",
            Kind::GrepWord => "grep_word",
            Kind::CommandHistory => "command_history",
            Kind::SearchHistory => "search_history",
            Kind::Quickfix => "qflist",
            Kind::Colorschemes => "colorschemes",
            Kind::GitFiles => "git_files",
            Kind::GitStatus => "git_status",
            Kind::GitDiff => "git_diff",
            Kind::GitLog => "git_log",
            Kind::GitLogFile => "git_log_file",
            Kind::GitBranches => "git_branches",
            Kind::LspDefinitions => "lsp_definitions",
            Kind::LspDeclarations => "lsp_declarations",
            Kind::LspReferences => "lsp_references",
            Kind::LspImplementations => "lsp_implementations",
            Kind::LspTypeDefinitions => "lsp_type_definitions",
            Kind::LspSymbols => "lsp_symbols",
            Kind::LspWorkspaceSymbols => "lsp_workspace_symbols",
            Kind::GithubIssues => "gh_issues",
            Kind::GithubPrs => "gh_prs",
            Kind::GithubDiscussions => "gh_discussions",
        }
    }

    /// 今の位置についてLSPへ1回だけ要求するpickerの、method・題・候補の表し方。
    pub fn lsp_request(self) -> Option<(&'static str, &'static str, lsp::Mode)> {
        let location = |method, title| Some((method, title, lsp::Mode::Location));
        match self {
            Kind::LspDefinitions => location("textDocument/definition", "LSP Definitions"),
            Kind::LspDeclarations => location("textDocument/declaration", "LSP Declarations"),
            Kind::LspReferences => location("textDocument/references", "LSP References"),
            Kind::LspImplementations => {
                location("textDocument/implementation", "LSP Implementations")
            }
            Kind::LspTypeDefinitions => {
                location("textDocument/typeDefinition", "LSP Type Definitions")
            }
            Kind::LspSymbols => Some((
                "textDocument/documentSymbol",
                "LSP Symbols",
                lsp::Mode::Symbol,
            )),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// 今のNeovimの状態から、`kind`のpickerを作る。
pub fn build(kind: Kind) -> Result<Picker> {
    let cwd = PathBuf::from(call_function::<String>("getcwd", [])?);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let (title, gather) = match kind {
        Kind::Files => ("Files".to_string(), files_in(cwd)),
        Kind::Dotfiles => {
            let config = PathBuf::from(call_function::<String>("stdpath", ["config".into()])?);
            ("Dotfiles".to_string(), files_in(config))
        }
        Kind::Grep => {
            let search: LiveSearch = Arc::new(move |query: &str, cancelled: &dyn Fn() -> bool| {
                if query.is_empty() {
                    return Some(Found::default());
                }
                grep::search(&cwd, query, Mode::Regex, GREP_MAX, cancelled)
            });
            ("Grep".to_string(), Gather::Live(search))
        }
        Kind::GrepWord => {
            let word: String = call_function("expand", ["<cword>".into()])?;
            if word.is_empty() {
                return Err(Error::new("カーソル下に単語がありません"));
            }
            let title = format!("Grep: {word}");
            let gather = Gather::Background(Box::new(move || {
                grep::search(&cwd, &word, Mode::Word, GREP_WORD_MAX, || false)
                    .map(|found| found.items)
                    .unwrap_or_default()
            }));
            (title, gather)
        }
        Kind::Buffers => (
            "Buffers".to_string(),
            Gather::Ready(buffers(&cwd, home.as_deref())?),
        ),
        Kind::Recent => {
            let current = current_file()?;
            let oldfiles = oldfiles()?;
            let gather = Gather::Background(Box::new(move || {
                oldfiles
                    .iter()
                    .filter(|path| path.is_file() && Some(*path) != current.as_ref())
                    .map(|path| Item::file(path, &cwd, home.as_deref()))
                    .collect()
            }));
            ("Recent".to_string(), gather)
        }
        Kind::Smart => {
            let current = current_file()?;
            let open: Vec<PathBuf> = listed_buffers()?
                .into_iter()
                .filter_map(|b| (!b.name.is_empty()).then(|| PathBuf::from(b.name)))
                .collect();
            let oldfiles = oldfiles()?;
            let gather = Gather::Background(Box::new(move || {
                smart(&cwd, current.as_deref(), &open, &oldfiles)
            }));
            ("Smart".to_string(), gather)
        }
        Kind::Projects => {
            let oldfiles = oldfiles()?;
            let gather = Gather::Background(Box::new(move || {
                projects(&oldfiles)
                    .into_iter()
                    .map(|root| Item::new(tilde(&root, home.as_deref()), Action::Project(root)))
                    .collect()
            }));
            ("Projects".to_string(), gather)
        }
        Kind::CommandHistory => (
            "Command History".to_string(),
            Gather::Ready(
                history("cmd")?
                    .into_iter()
                    .map(|cmd| Item::new(cmd.clone(), Action::Command(cmd)))
                    .collect(),
            ),
        ),
        Kind::SearchHistory => (
            "Search History".to_string(),
            Gather::Ready(
                history("search")?
                    .into_iter()
                    .map(|pattern| Item::new(pattern.clone(), Action::Search(pattern)))
                    .collect(),
            ),
        ),
        Kind::Quickfix => (
            "Quickfix".to_string(),
            Gather::Ready(quickfix(&cwd, home.as_deref())?),
        ),
        Kind::Colorschemes => {
            let names: Vec<String> = call_function("getcompletion", ["".into(), "color".into()])?;
            let items = names
                .into_iter()
                .map(|name| Item::new(name.clone(), Action::Colorscheme(name)))
                .collect();
            ("Colorschemes".to_string(), Gather::Ready(items))
        }
        Kind::GitFiles | Kind::GitStatus | Kind::GitDiff | Kind::GitLog | Kind::GitBranches => {
            let root = git::root_of(&cwd)
                .ok_or_else(|| Error::new("gitのリポジトリの中ではありません"))?;
            let (title, collect): (&str, GitCollect) = match kind {
                Kind::GitFiles => ("Git Files", git::files),
                Kind::GitStatus => ("Git Status", git::status),
                Kind::GitDiff => ("Git Diff", git::hunks),
                Kind::GitLog => ("Git Log", |root, _, _| git::log(root, None)),
                _ => ("Git Branches", |root, _, _| git::branches(root)),
            };
            let gather =
                Gather::Background(Box::new(move || collect(&root, &cwd, home.as_deref())));
            (title.to_string(), gather)
        }
        Kind::GitLogFile => {
            let file = current_file()?
                .and_then(|file| file.canonicalize().ok())
                .ok_or_else(|| Error::new("ファイルを開いていません"))?;
            let root = file
                .parent()
                .and_then(git::root_of)
                .ok_or_else(|| Error::new("gitのリポジトリの中ではありません"))?;
            let title = format!("Git Log: {}", display_path(&file, &root, None));
            let gather = Gather::Background(Box::new(move || git::log(&root, Some(&file))));
            (title, gather)
        }
        Kind::GithubIssues | Kind::GithubPrs | Kind::GithubDiscussions => {
            let topic = match kind {
                Kind::GithubIssues => Topic::Issues,
                Kind::GithubPrs => Topic::Prs,
                _ => Topic::Discussions,
            };
            (
                topic.title().to_string(),
                Gather::Live(github::live(topic, cwd)),
            )
        }
        Kind::LspWorkspaceSymbols => return lsp::workspace_symbols(Buffer::current().handle()),
        // 位置についての要求は`lsp::request`で送り、結果が届いてから開く。
        Kind::LspDefinitions
        | Kind::LspDeclarations
        | Kind::LspReferences
        | Kind::LspImplementations
        | Kind::LspTypeDefinitions
        | Kind::LspSymbols => return Err(Error::new("LSPの結果を待たずに開けません")),
    };
    Ok(Picker {
        title,
        gather,
        choice: None,
    })
}

fn files_in(root: PathBuf) -> Gather {
    Gather::Background(Box::new(move || {
        files::list(&root)
            .into_iter()
            .map(|relative| Item::file(&root.join(relative), &root, None))
            .collect()
    }))
}

/// 開いているbuffer・最近のファイル・`cwd`以下のファイルを、この順に重複なく並べる。
/// `cwd`の外と今のファイルは除く。前の2つは同じ程度の一致なら先に並ぶ。
fn smart(cwd: &Path, current: Option<&Path>, open: &[PathBuf], oldfiles: &[PathBuf]) -> Vec<Item> {
    let mut seen: HashSet<PathBuf> = current.map(Path::to_path_buf).into_iter().collect();
    let mut items = Vec::new();
    let mut add = |path: PathBuf, bonus: u32| {
        if path.starts_with(cwd) && path.is_file() && seen.insert(path.clone()) {
            items.push(Item::file(&path, cwd, None).with_bonus(bonus));
        }
    };
    for path in open {
        add(path.clone(), BUFFER_BONUS);
    }
    for path in oldfiles {
        add(path.clone(), RECENT_BONUS);
    }
    for relative in files::list(cwd) {
        add(cwd.join(relative), 0);
    }
    items
}

/// 最近のファイルを含むgitのrootを、新しい順に重複なく返す。
fn projects(oldfiles: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    oldfiles
        .iter()
        .filter(|path| path.is_file())
        .filter_map(|path| git_root(path.parent()?))
        .filter(|root| seen.insert(root.clone()))
        .collect()
}

struct BufInfo {
    bufnr: i32,
    name: String,
    lastused: i64,
    changed: bool,
}

/// `buflisted`のbuffer。
fn listed_buffers() -> Result<Vec<BufInfo>> {
    let infos: Vec<Value> = call_function("getbufinfo", [dict([("buflisted", 1.into())])])?;
    Ok(infos
        .iter()
        .filter_map(|info| {
            let int = |key: &str| match info.get(key) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            };
            Some(BufInfo {
                bufnr: i32::try_from(int("bufnr")?).ok()?,
                name: info.get("name")?.as_str()?.to_string(),
                lastused: int("lastused").unwrap_or(0),
                changed: int("changed").unwrap_or(0) != 0,
            })
        })
        .collect())
}

/// 最後に使った順のbuffer。変更があれば末尾に`[+]`を付ける。
fn buffers(cwd: &Path, home: Option<&Path>) -> Result<Vec<Item>> {
    let mut infos = listed_buffers()?;
    infos.sort_by_key(|info| std::cmp::Reverse(info.lastused));
    Ok(infos
        .into_iter()
        .map(|info| {
            let mut text = if info.name.is_empty() {
                format!("[No Name] {}", info.bufnr)
            } else {
                display_path(Path::new(&info.name), cwd, home)
            };
            if info.changed {
                text.push_str(" [+]");
            }
            Item::new(text, Action::Buffer(info.bufnr))
        })
        .collect())
}

fn current_file() -> Result<Option<PathBuf>> {
    let name = Buffer::current().name()?;
    Ok((!name.is_empty()).then(|| PathBuf::from(name)))
}

fn oldfiles() -> Result<Vec<PathBuf>> {
    let files: Vec<String> = api("nvim_get_vvar", ["oldfiles".into()])?;
    Ok(files.into_iter().map(PathBuf::from).collect())
}

/// `kind`（`cmd`・`search`）の履歴を、新しい順に重複なく返す。
fn history(kind: &str) -> Result<Vec<String>> {
    // 履歴は数千件になりうるので、1件ずつRustから呼ばずにLuaでまとめて読む。
    const CODE: &str = r#"(function(kind)
  local seen, out = {}, {}
  for i = vim.fn.histnr(kind), 1, -1 do
    local entry = vim.fn.histget(kind, i)
    if entry ~= "" and not seen[entry] then
      seen[entry] = true
      out[#out + 1] = entry
    end
  end
  return out
end)(_A)"#;
    call_function("luaeval", [CODE.into(), kind.into()])
}

/// quickfixの項目。位置を持つものは`path:行:列: 本文`で表す。
fn quickfix(cwd: &Path, home: Option<&Path>) -> Result<Vec<Item>> {
    let entries: Vec<Value> = call_function("getqflist", [])?;
    let mut items = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let int = |key: &str| match entry.get(key) {
            Some(Value::Int(n)) => *n,
            _ => 0,
        };
        let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
        let bufnr = int("bufnr");
        let item = if int("valid") != 0 && bufnr > 0 {
            let name: String = call_function("bufname", [bufnr.into()])?;
            let path = display_path(Path::new(&name), cwd, home);
            Item::new(
                format!("{path}:{}:{}: {text}", int("lnum"), int("col")),
                Action::Quickfix(i + 1),
            )
        } else {
            Item::new(text, Action::None)
        };
        items.push(item);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn kind_names_round_trip() {
        for kind in Kind::ALL {
            assert_eq!(Kind::from_name(kind.name()), Some(kind));
        }
        assert_eq!(Kind::from_name("unknown"), None);
    }

    #[test]
    fn smart_orders_buffers_recent_files_without_duplicates() {
        let root = std::env::temp_dir().join(format!("nvim-config-smart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cwd = root.join("repo");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        for path in ["src/a.rs", "src/b.rs", "src/c.rs", "src/current.rs"] {
            fs::write(cwd.join(path), "").unwrap();
        }
        fs::write(root.join("outside/x.rs"), "").unwrap();

        let open = [cwd.join("src/b.rs"), cwd.join("src/current.rs")];
        let oldfiles = [
            root.join("outside/x.rs"),
            cwd.join("src/b.rs"),
            cwd.join("src/c.rs"),
            cwd.join("src/gone.rs"),
        ];
        let items = smart(&cwd, Some(&cwd.join("src/current.rs")), &open, &oldfiles);
        let projects = projects(&[cwd.join("src/a.rs")]);
        fs::remove_dir_all(&root).unwrap();

        let shown: Vec<(&str, u32)> = items.iter().map(|i| (i.text.as_str(), i.bonus)).collect();
        assert_eq!(
            shown,
            [
                ("src/b.rs", BUFFER_BONUS),
                ("src/c.rs", RECENT_BONUS),
                ("src/a.rs", 0),
            ]
        );
        // `.git`が無いので、temp_dirの外にrepositoryがなければrootは見つからない。
        assert!(projects.iter().all(|p| !p.starts_with(&root)));
    }
}
