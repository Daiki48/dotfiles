//! git系pickerの候補。`git`の出力を読むだけで、Neovim APIは使わない（別スレッドで動く）。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::item::{Action, Item, display_path};

/// logで読むcommitの数の上限。
const LOG_MAX: &str = "2000";
/// diffの行を表示するときの長さの上限（byte）。
const TEXT_MAX: usize = 200;

/// `root`で`git`を実行し、成功したときの標準出力を返す。
pub fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        // 読むだけの操作で`index.lock`を取らない。
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("gitを実行できません: {err}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn file_item(root: &Path, relative: &str, text: String, pos: Option<(usize, usize)>) -> Item {
    Item::new(
        text,
        Action::File {
            path: root.join(relative),
            pos,
        },
    )
}

/// 追跡しているファイル。表示は`cwd`からの相対パス。
pub fn files(root: &Path, cwd: &Path, home: Option<&Path>) -> Vec<Item> {
    let Ok(output) = run(root, &["ls-files", "-z", "--cached"]) else {
        return Vec::new();
    };
    output
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            let path = root.join(String::from_utf8_lossy(path).as_ref());
            Item::file(&path, cwd, home)
        })
        .collect()
}

/// 変更のあるファイル。`XY path`（`git status --short`と同じ）で表す。
pub fn status(root: &Path, cwd: &Path, home: Option<&Path>) -> Vec<Item> {
    let Ok(output) = run(root, &["status", "--porcelain=v1", "-z", "-uall"]) else {
        return Vec::new();
    };
    parse_status(&output)
        .into_iter()
        .map(|(code, relative)| {
            let shown = display_path(&root.join(&relative), cwd, home);
            file_item(root, &relative, format!("{code} {shown}"), None)
        })
        .collect()
}

/// `git status --porcelain=v1 -z`を、状態の2文字とパスの組にする。
fn parse_status(output: &[u8]) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut records = output.split(|b| *b == 0);
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let code = String::from_utf8_lossy(&record[..2]).into_owned();
        // リネーム・コピーは、次の項目が元のパス。
        if code.contains(['R', 'C']) {
            records.next();
        }
        entries.push((code, String::from_utf8_lossy(&record[3..]).into_owned()));
    }
    entries
}

/// 作業ツリーの変更の塊（hunk）。`path:行: 最初の変更行`で表し、その行を開く。
pub fn hunks(root: &Path, cwd: &Path, home: Option<&Path>) -> Vec<Item> {
    let Ok(output) = run(
        root,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "-U0",
            // `diff.noprefix`などの設定によらず`a/`・`b/`を付ける。
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
    ) else {
        return Vec::new();
    };
    parse_hunks(&String::from_utf8_lossy(&output))
        .into_iter()
        .map(|(relative, line, text)| {
            let shown = display_path(&root.join(&relative), cwd, home);
            file_item(
                root,
                &relative,
                format!("{shown}:{line}: {text}"),
                Some((line, 0)),
            )
        })
        .collect()
}

/// `git diff -U0`を、パス・新しい側の行（1から）・最初の変更行の組にする。
fn parse_hunks(diff: &str) -> Vec<(String, usize, String)> {
    let mut hunks: Vec<(String, usize, String)> = Vec::new();
    let mut path: Option<String> = None;
    // 本文を探している途中のhunk（`hunks`の位置）。
    let mut open: Option<usize> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            // 削除されたファイルは`+++ /dev/null`になる。
            path = rest.strip_prefix("b/").map(str::to_string);
            open = None;
        } else if line.starts_with("--- ") || line.starts_with("diff --git ") {
            open = None;
        } else if let Some(header) = line.strip_prefix("@@ ") {
            let Some(path) = &path else { continue };
            // `@@ -a,b +c,d @@`の`c`。削除だけのhunkは直前の行（0なら1行目）を指す。
            let start = header
                .split_whitespace()
                .find_map(|part| part.strip_prefix('+'))
                .and_then(|part| part.split(',').next()?.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            hunks.push((path.clone(), start, String::new()));
            open = Some(hunks.len() - 1);
        } else if let Some(index) = open
            && (line.starts_with('+') || line.starts_with('-'))
        {
            let text = &mut hunks[index].2;
            if text.is_empty() {
                *text = cut(line, TEXT_MAX);
            }
            if line.starts_with('+') {
                // 追加した行があれば、それを代表にする。
                *text = cut(line, TEXT_MAX);
                open = None;
            }
        }
    }
    hunks
}

/// `max` byte以内で、文字の境界で切る。
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// commitの一覧。`file`があれば、そのファイルの履歴（リネームを追う）。
pub fn log(root: &Path, file: Option<&Path>) -> Vec<Item> {
    let mut args = vec![
        "log",
        "--no-color",
        "--date=short",
        "--format=%h%x00%ad%x00%an%x00%s",
        "-n",
        LOG_MAX,
    ];
    let file_arg = file.map(|f| f.to_string_lossy().into_owned());
    if let Some(file) = &file_arg {
        args.extend(["--follow", "--", file.as_str()]);
    }
    let Ok(output) = run(root, &args) else {
        return Vec::new();
    };
    parse_log(&String::from_utf8_lossy(&output))
        .into_iter()
        .map(|(hash, text)| {
            Item::new(
                text,
                Action::Commit {
                    root: root.to_path_buf(),
                    hash,
                    file: file.map(Path::to_path_buf),
                },
            )
        })
        .collect()
}

/// `hash\0date\0author\0subject`の行を、hashと表示の組にする。
fn parse_log(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let (hash, date, author) = (fields.next()?, fields.next()?, fields.next()?);
            let subject = fields.next().unwrap_or("");
            Some((
                hash.to_string(),
                format!("{hash} {date} {subject} ({author})"),
            ))
        })
        .collect()
}

/// ローカルとリモートのbranch。今のbranchには`*`を付ける。
pub fn branches(root: &Path) -> Vec<Item> {
    let Ok(output) = run(
        root,
        &[
            "branch",
            "--all",
            "--no-color",
            "--format=%(HEAD)%00%(refname)%00%(refname:short)%00%(contents:subject)",
        ],
    ) else {
        return Vec::new();
    };
    parse_branches(&String::from_utf8_lossy(&output))
        .into_iter()
        .map(|(current, name, subject)| {
            let mark = if current { '*' } else { ' ' };
            Item::new(
                format!("{mark} {name}  {subject}"),
                Action::Branch {
                    root: root.to_path_buf(),
                    name,
                },
            )
        })
        .collect()
}

/// `HEAD\0refname\0short\0subject`の行を読む。`origin/HEAD`などの別名は除く。
fn parse_branches(output: &str) -> Vec<(bool, String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let (head, refname, short) = (fields.next()?, fields.next()?, fields.next()?);
            let subject = fields.next().unwrap_or("");
            // detached HEADは`(HEAD detached at …)`になり、refnameを持たない。
            if !refname.starts_with("refs/") || refname.ends_with("/HEAD") {
                return None;
            }
            Some((head == "*", short.to_string(), subject.to_string()))
        })
        .collect()
}

/// 切り替える先のローカルbranchの名前。リモートbranchは、同じ名前のローカルbranchにする
/// （`git switch`がリモートを追うbranchを作る）。
pub fn local_name(name: &str, remotes: &[String]) -> String {
    remotes
        .iter()
        .find_map(|remote| name.strip_prefix(&format!("{remote}/")))
        .unwrap_or(name)
        .to_string()
}

/// `path`を含むgitのroot。
pub fn root_of(dir: &Path) -> Option<PathBuf> {
    let output = run(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let root = String::from_utf8_lossy(&output).trim_end().to_string();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_with_renames() {
        let output = b"R  new.rs\0old.rs\0 M src/a.rs\0?? x y.txt\0";
        assert_eq!(
            parse_status(output),
            [
                ("R ".to_string(), "new.rs".to_string()),
                (" M".to_string(), "src/a.rs".to_string()),
                ("??".to_string(), "x y.txt".to_string()),
            ]
        );
    }

    #[test]
    fn parses_hunks_and_prefers_added_lines() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -3 +3 @@ fn main() {
-    old();
+    new();
@@ -10,2 +9,0 @@
-gone1
-gone2
@@ -0,0 +1 @@
+// head
diff --git a/b.txt b/b.txt
deleted file mode 100644
--- a/b.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";
        assert_eq!(
            parse_hunks(diff),
            [
                ("src/a.rs".to_string(), 3, "+    new();".to_string()),
                ("src/a.rs".to_string(), 9, "-gone1".to_string()),
                ("src/a.rs".to_string(), 1, "+// head".to_string()),
            ]
        );
        assert_eq!(cut("あいう", 4), "あ");
    }

    #[test]
    fn parses_log_and_branches() {
        assert_eq!(
            parse_log("abc1234\x002026-01-02\x00Alice\x00Fix: a\0b\n"),
            [(
                "abc1234".to_string(),
                "abc1234 2026-01-02 Fix: a (Alice)".to_string()
            )]
        );
        let branches = "\
*\x00refs/heads/main\x00main\x00Merge
 \x00refs/heads/feat/x\x00feat/x\x00Add x
 \x00refs/remotes/origin/HEAD\x00origin\x00Merge
 \x00refs/remotes/origin/main\x00origin/main\x00Merge
*\x00(HEAD detached at abc)\x00(HEAD detached at abc)\x00Old
";
        let names: Vec<(bool, String)> = parse_branches(branches)
            .into_iter()
            .map(|(current, name, _)| (current, name))
            .collect();
        assert_eq!(
            names,
            [
                (true, "main".to_string()),
                (false, "feat/x".to_string()),
                (false, "origin/main".to_string()),
            ]
        );
        let remotes = ["origin".to_string()];
        assert_eq!(local_name("origin/feat/y", &remotes), "feat/y");
        assert_eq!(local_name("feat/x", &remotes), "feat/x");
    }
}
