//! ファインダーの候補と、選んだときの動作。Neovim APIは使わないので、別スレッドで作れる。

use std::path::{Path, PathBuf};

use super::matcher::Candidate;

/// 候補の1件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// 照合し、表示する文字列。
    pub text: String,
    pub action: Action,
    /// 絞り込みのスコアに足す値。
    pub bonus: u32,
    /// 入力を使わずに集めた候補（grep）で、強調するbyte範囲。
    pub marks: Vec<(usize, usize)>,
}

impl Item {
    pub fn new(text: impl Into<String>, action: Action) -> Self {
        Self {
            text: text.into(),
            action,
            bonus: 0,
            marks: Vec::new(),
        }
    }

    pub fn with_bonus(mut self, bonus: u32) -> Self {
        self.bonus = bonus;
        self
    }

    /// ファイルを開く候補。表示は`base`からの相対パス（外なら`~`付きの絶対パス）にする。
    pub fn file(path: &Path, base: &Path, home: Option<&Path>) -> Self {
        Self::new(
            display_path(path, base, home),
            Action::File {
                path: path.to_path_buf(),
                pos: None,
            },
        )
    }
}

impl Candidate for Item {
    fn text(&self) -> &str {
        &self.text
    }

    fn bonus(&self) -> u32 {
        self.bonus
    }
}

/// 候補を選んだときの動作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// ファイルを開く。`pos`は行（1から）と列（byte、0から）。
    File {
        path: PathBuf,
        pos: Option<(usize, usize)>,
    },
    /// bufferへ移る。
    Buffer(i32),
    /// quickfixの項目（1から）へ移る。
    Quickfix(usize),
    /// Exコマンドを実行する（コマンド履歴）。
    Command(String),
    /// 検索する（検索履歴）。
    Search(String),
    Colorscheme(String),
    /// tabのカレントディレクトリを移し、そこでファイルを探す。
    Project(PathBuf),
    /// commitの内容（`git show`）を表示する。`file`はファイルの履歴から選んだときのファイル。
    Commit {
        root: PathBuf,
        hash: String,
        file: Option<PathBuf>,
    },
    /// branchへ切り替える（`git switch`）。
    Branch {
        root: PathBuf,
        name: String,
    },
    /// `vim.ui.select`の選択。`id`は呼び出しごとの番号、`index`は1から。
    Choice {
        id: i64,
        index: usize,
    },
    /// 今のリポジトリのIssue・PR・Discussionの詳細を開く。
    GitHub(crate::harness::GithubItem),
    /// `finder::pick`で値を選ぶ。
    Pick(String),
    /// 何もしない（位置を持たないquickfixの行など）。
    None,
}

/// `path`を、`base`の中なら相対パス、`home`の中なら`~/`付き、それ以外は絶対パスで表す。
pub fn display_path(path: &Path, base: &Path, home: Option<&Path>) -> String {
    if let Ok(relative) = path.strip_prefix(base)
        && !relative.as_os_str().is_empty()
    {
        return relative.to_string_lossy().into_owned();
    }
    tilde(path, home)
}

/// `path`を、`home`の中なら`~/`付き、それ以外は絶対パスで表す。
pub fn tilde(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(relative) = path.strip_prefix(home)
    {
        return if relative.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", relative.to_string_lossy())
        };
    }
    path.to_string_lossy().into_owned()
}

/// `path`（ファイルかディレクトリ）を含む最も近いgitのroot。
pub fn git_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn display_path_prefers_relative_then_home() {
        let base = Path::new("/home/u/repo");
        let home = Some(Path::new("/home/u"));
        let show = |p: &str| display_path(Path::new(p), base, home);
        assert_eq!(show("/home/u/repo/src/main.rs"), "src/main.rs");
        assert_eq!(show("/home/u/other/a.txt"), "~/other/a.txt");
        assert_eq!(show("/home/u"), "~");
        assert_eq!(show("/etc/hosts"), "/etc/hosts");
        // 似た名前の別ディレクトリは中とみなさない。
        assert_eq!(show("/home/u/repo2/a"), "~/repo2/a");
        assert_eq!(display_path(Path::new("/x/y"), base, None), "/x/y");
    }

    #[test]
    fn git_root_finds_nearest_repository() {
        let root = std::env::temp_dir().join(format!("nvim-config-gitroot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("repo/.git")).unwrap();
        fs::create_dir_all(root.join("repo/src/deep")).unwrap();
        fs::create_dir_all(root.join("plain")).unwrap();

        let found = git_root(&root.join("repo/src/deep/file.rs"));
        let none = git_root(&root.join("plain/file.rs"));
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(found, Some(root.join("repo")));
        // temp_dirの上にgitのrepositoryがなければ見つからない。
        assert!(none.is_none_or(|p| !p.starts_with(&root)));
    }
}
