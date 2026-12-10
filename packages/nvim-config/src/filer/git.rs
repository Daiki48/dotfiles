//! ファイラーの各行に出すgitの状態。`git status --porcelain=v1 -z --ignored`を読む。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 1つのパスの状態。`index`はstage済みの変更、`worktree`は作業ツリーの変更
/// （`git status --short`の左と右の文字）。変更が無ければ空白。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub index: char,
    pub worktree: char,
}

/// `git status`の1行。`dir`は末尾が`/`の行（未追跡・無視されたディレクトリ）。
#[derive(Debug, PartialEq, Eq)]
struct Line {
    path: PathBuf,
    dir: bool,
    status: Status,
}

/// あるディレクトリから見たリポジトリの状態。
#[derive(Debug)]
pub struct Repo {
    /// ルートからのディレクトリの相対パス。
    dir: PathBuf,
    lines: Vec<Line>,
}

/// `dir`のgitの状態を読む。gitの管理外、またはgitが無ければ`None`。
pub fn read(dir: &Path) -> Option<Repo> {
    let root = run(dir, &["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(String::from_utf8_lossy(&root).trim_end_matches('\n'));
    // gitはsymlinkを解決したパスを返すため、こちらも解決してから比べる。
    let real = dir.canonicalize().ok()?;
    let relative = real.strip_prefix(root.canonicalize().ok()?).ok()?;
    let output = run(
        dir,
        &["status", "--porcelain=v1", "-z", "--ignored", "--", "."],
    )?;
    Some(Repo {
        dir: relative.to_path_buf(),
        lines: parse(&output),
    })
}

fn run(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        // 表示のためだけに`index.lock`を取らない（並行するgit操作を妨げないように）。
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

fn parse(output: &[u8]) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut records = output.split(|b| *b == 0);
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let (index, worktree) = (char::from(record[0]), char::from(record[1]));
        // リネーム・コピーは、次の項目が元のパス。
        if matches!(index, 'R' | 'C') || matches!(worktree, 'R' | 'C') {
            records.next();
        }
        let path = String::from_utf8_lossy(&record[3..]).into_owned();
        let dir = path.ends_with('/');
        lines.push(Line {
            path: PathBuf::from(path.trim_end_matches('/')),
            dir,
            status: Status { index, worktree },
        });
    }
    lines
}

/// 状態の重要さ。ディレクトリには、中身で一番重要な状態を出す。
fn rank(c: char) -> u8 {
    match c {
        'U' => 5,
        'D' => 4,
        'M' | 'A' | 'R' | 'C' | 'T' => 3,
        '?' => 2,
        '!' => 1,
        _ => 0,
    }
}

impl Repo {
    /// ディレクトリの中の項目`name`の状態。
    pub fn status(&self, name: &str, is_dir: bool) -> Option<Status> {
        let path = self.dir.join(name);
        // 未追跡・無視されたディレクトリの中は、そのディレクトリと同じ状態。
        if let Some(line) = self
            .lines
            .iter()
            .find(|l| (l.dir && path.starts_with(&l.path)) || (!l.dir && l.path == path && !is_dir))
        {
            return Some(line.status);
        }
        if !is_dir {
            return None;
        }
        // 無視されたファイルは、中に含むディレクトリの状態にしない。
        let mut found: Option<Status> = None;
        for line in self
            .lines
            .iter()
            .filter(|l| l.path != path && l.path.starts_with(&path) && l.status.index != '!')
        {
            let s = found.get_or_insert(Status {
                index: ' ',
                worktree: ' ',
            });
            if rank(line.status.index) > rank(s.index) {
                s.index = line.status.index;
            }
            if rank(line.status.worktree) > rank(s.worktree) {
                s.worktree = line.status.worktree;
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(dir: &str) -> Repo {
        let output = b"R  a/b/g\0a/b/f\0A  a/b/new\0 M a/m\0?? .gitignore\0?? u/\0!! ign/\0!! a/x.log\0UU c.txt\0";
        Repo {
            dir: PathBuf::from(dir),
            lines: parse(output),
        }
    }

    fn s(index: char, worktree: char) -> Option<Status> {
        Some(Status { index, worktree })
    }

    #[test]
    fn parses_renames_and_directory_lines() {
        let lines = repo("").lines;
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0].path, PathBuf::from("a/b/g"));
        assert_eq!(lines[4].path, PathBuf::from("u"));
        assert!(lines[4].dir && !lines[3].dir);
    }

    #[test]
    fn status_of_files_and_directories() {
        let root = repo("");
        assert_eq!(root.status("c.txt", false), s('U', 'U'));
        assert_eq!(root.status(".gitignore", false), s('?', '?'));
        // 中身で一番重要な状態。無視されたa/x.logは含めない。
        assert_eq!(root.status("a", true), s('R', 'M'));
        assert_eq!(root.status("u", true), s('?', '?'));
        assert_eq!(root.status("ign", true), s('!', '!'));
        assert_eq!(root.status("clean.txt", false), None);

        let a = repo("a");
        assert_eq!(a.status("m", false), s(' ', 'M'));
        assert_eq!(a.status("x.log", false), s('!', '!'));
        assert_eq!(a.status("b", true), s('R', ' '));
        // 未追跡・無視されたディレクトリの中。
        assert_eq!(repo("u").status("x", false), s('?', '?'));
        assert_eq!(repo("ign/deep").status("y", true), s('!', '!'));
        // 同じ名前のファイルの状態を、ディレクトリに使わない。
        assert_eq!(repo("").status("c.txt", true), None);
    }
}
