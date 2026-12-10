//! `rg --json`で検索する。Neovim APIは使わないので、別スレッドで動かせる。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde_json::Value as Json;

use super::item::{Action, Item};

/// 中断を確かめる間隔。
const POLL: Duration = Duration::from_millis(20);
/// 1行に表示する本文の上限（byte）。
const MAX_TEXT: usize = 300;

/// 検索の結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub items: Vec<Item>,
    /// `max`件で打ち切ったか。
    pub truncated: bool,
    /// rgが失敗したときのメッセージ（正規表現の誤りなど）。
    pub error: Option<String>,
}

/// 検索の仕方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 正規表現（大文字を含むときだけ大文字小文字を区別する）。
    Regex,
    /// 単語として完全一致。
    Word,
}

/// `root`以下を`pattern`で検索し、最大`max`件を返す。隠しファイルも対象にし、`.git`と
/// ignoreの対象は除く。`cancelled`がtrueを返したらrgを止めて`None`を返す。
pub fn search(
    root: &Path,
    pattern: &str,
    mode: Mode,
    max: usize,
    cancelled: impl Fn() -> bool,
) -> Option<Found> {
    let mut command = Command::new("rg");
    command
        .args(["--json", "--hidden", "--glob", "!.git", "--smart-case"])
        .args(match mode {
            Mode::Regex => &[][..],
            Mode::Word => &["--fixed-strings", "--word-regexp", "--case-sensitive"][..],
        })
        .arg("--")
        .arg(pattern)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Some(Found {
                error: Some(format!("rgを起動できません: {err}")),
                ..Found::default()
            });
        }
    };
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;

    // 読むのは別スレッドに任せ、こちらは一定間隔で中断を確かめる。
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut found = Found::default();
    loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match rx.recv_timeout(POLL) {
            Ok(line) => {
                if let Some(item) = parse_line(root, &line) {
                    found.items.push(item);
                    if found.items.len() >= max {
                        found.truncated = true;
                        let _ = child.kill();
                        break;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().ok();
    // 2は失敗（1は一致なし）。打ち切ったときはkillしたので見ない。
    if !found.truncated && status.and_then(|s| s.code()) == Some(2) {
        let mut message = String::new();
        let _ = BufReader::new(stderr).read_line(&mut message);
        found.error = Some(message.trim().to_string());
    }
    Some(found)
}

/// `rg --json`の1行から、一致した行の候補を作る。表示は`path:行:列: 本文`。
pub fn parse_line(root: &Path, line: &str) -> Option<Item> {
    let json: Json = serde_json::from_str(line).ok()?;
    if json.get("type")?.as_str()? != "match" {
        return None;
    }
    let data = json.get("data")?;
    let path = data.get("path")?.get("text")?.as_str()?;
    let line_number = usize::try_from(data.get("line_number")?.as_u64()?).ok()?;
    let body = data.get("lines")?.get("text")?.as_str()?;
    let body = body.trim_end_matches(['\n', '\r']);
    let body = &body[..floor_char_boundary(body, MAX_TEXT)];

    let submatches: Vec<(usize, usize)> = data
        .get("submatches")?
        .as_array()?
        .iter()
        .filter_map(|m| {
            let start = usize::try_from(m.get("start")?.as_u64()?).ok()?;
            let end = usize::try_from(m.get("end")?.as_u64()?).ok()?;
            Some((start, end))
        })
        .collect();
    let col = submatches.first().map_or(0, |&(start, _)| start);

    let prefix = format!("{path}:{line_number}:{}: ", col + 1);
    let marks = submatches
        .iter()
        .filter(|&&(start, _)| start < body.len())
        .map(|&(start, end)| (prefix.len() + start, prefix.len() + end.min(body.len())))
        .collect();
    let mut item = Item::new(
        format!("{prefix}{body}"),
        Action::File {
            path: absolute(root, path),
            pos: Some((line_number, col)),
        },
    );
    item.marks = marks;
    Some(item)
}

fn absolute(root: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path.strip_prefix("./").unwrap_or(path))
    }
}

/// `max`以下で最大の文字境界。
fn floor_char_boundary(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    (0..=max)
        .rev()
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_match_lines_only() {
        let root = Path::new("/repo");
        let line = r#"{"type":"match","data":{"path":{"text":"src/lib.rs"},"lines":{"text":"pub fn rank(x: rank)\n"},"line_number":32,"absolute_offset":1,"submatches":[{"match":{"text":"rank"},"start":7,"end":11},{"match":{"text":"rank"},"start":15,"end":19}]}}"#;
        let item = parse_line(root, line).unwrap();
        assert_eq!(item.text, "src/lib.rs:32:8: pub fn rank(x: rank)");
        let marked: Vec<&str> = item.marks.iter().map(|&(s, e)| &item.text[s..e]).collect();
        assert_eq!(marked, ["rank", "rank"]);
        assert_eq!(
            item.action,
            Action::File {
                path: PathBuf::from("/repo/src/lib.rs"),
                pos: Some((32, 7)),
            }
        );

        let begin = r#"{"type":"begin","data":{"path":{"text":"src/lib.rs"}}}"#;
        assert_eq!(parse_line(root, begin), None);
        // UTF-8でないパスは`bytes`で来るので除く。
        let bytes = r#"{"type":"match","data":{"path":{"bytes":"/w=="},"lines":{"text":"a"},"line_number":1,"submatches":[]}}"#;
        assert_eq!(parse_line(root, bytes), None);
    }

    #[test]
    fn long_lines_are_cut_at_char_boundary() {
        let body = "あ".repeat(200);
        let line = format!(
            r#"{{"type":"match","data":{{"path":{{"text":"a"}},"lines":{{"text":"{body}"}},"line_number":1,"submatches":[{{"match":{{"text":"あ"}},"start":3,"end":6}},{{"match":{{"text":"あ"}},"start":597,"end":600}}]}}}}"#
        );
        let item = parse_line(Path::new("/r"), &line).unwrap();
        let body = item.text.split_once(": ").unwrap().1;
        assert!(body.len() <= MAX_TEXT);
        // 切った先の一致は強調しない。
        assert_eq!(item.marks.len(), 1);
    }

    #[test]
    fn search_runs_rg_and_reports_errors() {
        // rgが無い環境（CIなど）では確かめられない。
        if Command::new("rg").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!("nvim-config-grep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("a.txt"), "foo bar\nfoobar\n").unwrap();
        fs::write(root.join(".hidden/b.txt"), "foo\n").unwrap();

        let regex = search(&root, "fo+", Mode::Regex, 100, || false).unwrap();
        let word = search(&root, "foo", Mode::Word, 100, || false).unwrap();
        let capped = search(&root, "foo", Mode::Regex, 1, || false).unwrap();
        let broken = search(&root, "(", Mode::Regex, 100, || false).unwrap();
        let cancelled = search(&root, "foo", Mode::Regex, 100, || true);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(regex.items.len(), 3);
        assert_eq!(word.items.len(), 2);
        assert!(capped.truncated && capped.items.len() == 1);
        assert!(broken.items.is_empty() && broken.error.is_some());
        assert_eq!(cancelled, None);
    }
}
