//! Git欄のデータ型、`git`・`df`出力の解析、表示ロジック。Neovim APIに依存しないためunit testで検証する。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::harness::ci::model::format_duration;

/// 表示するcommitの件数。
pub const LOG_LIMIT: usize = 10;

/// ディスク使用率の警告しきい値（%）。
const DISK_WARN: u32 = 90;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Branch {
    /// branch名。detached HEADでは`None`。
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Staged,
    Unstaged,
    Untracked,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub area: Area,
    /// `M`・`A`・`D`・`R`などの記号。
    pub code: char,
    /// リポジトリ直下からの相対path。
    pub path: String,
    /// rename・copyの元のpath。
    pub orig: Option<String>,
}

/// diffの片側に置く内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Side {
    /// 存在しない（追加・削除の反対側）。
    Empty,
    /// `git show`で取り出す版（`HEAD:path`や`:path`）。
    Rev(String),
    /// 作業ツリーの実ファイル（編集できる）。
    File(PathBuf),
}

/// 変更の左右（変更前・変更後）。diffにできない場合は`None`。
pub fn diff_sides(root: &Path, change: &Change) -> Option<(Side, Side)> {
    let path = &change.path;
    match change.area {
        Area::Staged => {
            let before = match change.code {
                'A' => Side::Empty,
                _ => Side::Rev(format!("HEAD:{}", change.orig.as_deref().unwrap_or(path))),
            };
            let after = match change.code {
                'D' => Side::Empty,
                _ => Side::Rev(format!(":{path}")),
            };
            Some((before, after))
        }
        Area::Unstaged => {
            let after = match change.code {
                'D' => Side::Empty,
                _ => Side::File(root.join(path)),
            };
            Some((Side::Rev(format!(":{path}")), after))
        }
        Area::Untracked | Area::Conflict => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub branch: Branch,
    pub changes: Vec<Change>,
}

impl Status {
    pub fn count(&self, area: Area) -> usize {
        self.changes.iter().filter(|c| c.area == area).count()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    pub sha: String,
    pub time: i64,
    pub subject: String,
    pub refs: String,
    pub unpushed: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub locked: bool,
    pub prunable: bool,
    /// 未commitの変更件数。取得できなければ`None`。
    pub changes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Disk {
    pub mount: String,
    pub used_percent: u32,
    pub available_kb: u64,
}

/// 1回の取得結果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub root: PathBuf,
    pub status: Status,
    pub log: Vec<Commit>,
    pub worktrees: Vec<Worktree>,
    pub disk: Option<Disk>,
}

/// 開閉できる欄。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Changes,
    Log,
    Worktrees,
}

/// 描画した行に対応する位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitLine {
    /// 開閉できる欄の見出し行。
    pub section: Option<Section>,
    /// `h`で畳む親の欄。
    pub parent: Option<Section>,
    /// `e`で開くファイル。
    pub file: Option<PathBuf>,
    /// `<CR>`でdiffを表示する変更。
    pub change: Option<Change>,
    /// `<CR>`で内容を表示するcommit。
    pub commit: Option<String>,
}

const EMPTY: GitLine = GitLine {
    section: None,
    parent: None,
    file: None,
    change: None,
    commit: None,
};

/// `git status --porcelain=v2 --branch`を解析する。
pub fn parse_status(text: &str) -> Status {
    let mut status = Status::default();
    for line in text.lines() {
        if let Some(header) = line.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.head" if value != "(detached)" => {
                    status.branch.head = Some(value.to_string());
                }
                "branch.upstream" => status.branch.upstream = Some(value.to_string()),
                "branch.ab" => {
                    for part in value.split_whitespace() {
                        if let Some(n) = part.strip_prefix('+') {
                            status.branch.ahead = n.parse().unwrap_or(0);
                        } else if let Some(n) = part.strip_prefix('-') {
                            status.branch.behind = n.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        let entry = match kind {
            // 通常: XY sub mH mI mW hH hI path
            "1" => rest.splitn(8, ' ').collect::<Vec<_>>(),
            // rename/copy: XY sub mH mI mW hH hI Xscore path<TAB>orig
            "2" => rest.splitn(9, ' ').collect::<Vec<_>>(),
            // 未解決のconflict: XY sub m1 m2 m3 mW h1 h2 h3 path
            "u" => {
                if let Some(path) = rest.splitn(10, ' ').nth(9) {
                    status.changes.push(Change {
                        area: Area::Conflict,
                        code: 'U',
                        path: path.to_string(),
                        orig: None,
                    });
                }
                continue;
            }
            "?" => {
                status.changes.push(Change {
                    area: Area::Untracked,
                    code: '?',
                    path: rest.to_string(),
                    orig: None,
                });
                continue;
            }
            _ => continue,
        };
        let (Some(xy), Some(path)) = (entry.first(), entry.last()) else {
            continue;
        };
        let mut parts = path.splitn(2, '\t');
        let path = parts.next().unwrap_or(path).to_string();
        let orig = parts.next().map(str::to_string);
        let mut codes = xy.chars();
        let (x, y) = (codes.next().unwrap_or('.'), codes.next().unwrap_or('.'));
        if x != '.' {
            status.changes.push(Change {
                area: Area::Staged,
                code: x,
                path: path.clone(),
                orig: orig.clone(),
            });
        }
        if y != '.' {
            status.changes.push(Change {
                area: Area::Unstaged,
                code: y,
                path,
                orig,
            });
        }
    }
    status
}

/// `git log --format=%H%x1f%ct%x1f%s%x1f%D`を解析する。
pub fn parse_log(text: &str, unpushed: &HashSet<String>) -> Vec<Commit> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\u{1f}');
            let sha = fields.next()?.to_string();
            let time = fields.next()?.parse().ok()?;
            let subject = fields.next().unwrap_or("").to_string();
            let refs = fields.next().unwrap_or("").to_string();
            Some(Commit {
                unpushed: unpushed.contains(&sha),
                sha,
                time,
                subject,
                refs,
            })
        })
        .collect()
}

/// `git worktree list --porcelain`を解析する。
pub fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in text.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                worktrees.extend(current.take());
                current = Some(Worktree {
                    path: PathBuf::from(value),
                    ..Worktree::default()
                });
            }
            "branch" => {
                if let Some(wt) = current.as_mut() {
                    wt.branch = Some(value.trim_start_matches("refs/heads/").to_string());
                }
            }
            "locked" => {
                if let Some(wt) = current.as_mut() {
                    wt.locked = true;
                }
            }
            "prunable" => {
                if let Some(wt) = current.as_mut() {
                    wt.prunable = true;
                }
            }
            _ => {}
        }
    }
    worktrees.extend(current);
    worktrees
}

/// `LC_ALL=C df -Pk <path>`の2行目を解析する。
pub fn parse_df(text: &str) -> Option<Disk> {
    let line = text.lines().nth(1)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    let used_percent = fields[4].trim_end_matches('%').parse().ok()?;
    let available_kb = fields[3].parse().ok()?;
    Some(Disk {
        mount: fields[5..].join(" "),
        used_percent,
        available_kb,
    })
}

/// KiBを`120G`のように表す。
pub fn format_size(kb: u64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    let mut value = kb as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 10.0 || unit == 0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// `$HOME`を`~`に置き換えて表示する。
fn display_path(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn arrow(open: bool) -> &'static str {
    if open { "▾" } else { "▸" }
}

/// 取得状態。
#[derive(Debug, Clone, PartialEq)]
pub enum GitState {
    Loading,
    Failed(String),
    Loaded(Box<Snapshot>),
}

/// Git欄の行と、行ごとの位置を返す。
pub fn render(
    state: &GitState,
    expanded: &HashSet<Section>,
    now: i64,
    home: Option<&std::path::Path>,
) -> Vec<(String, GitLine)> {
    let snapshot = match state {
        GitState::Loading => return vec![("Git  取得中…".to_string(), EMPTY)],
        GitState::Failed(err) => return vec![(format!("Git  取得できません: {err}"), EMPTY)],
        GitState::Loaded(snapshot) => snapshot,
    };
    let mut lines = Vec::new();
    let branch = &snapshot.status.branch;

    let mut header = format!(
        "Git  {}",
        branch.head.as_deref().unwrap_or("(detached HEAD)")
    );
    match &branch.upstream {
        Some(upstream) => {
            header.push_str(&format!(" → {upstream}"));
            header.push_str(&format!(
                "  ↑{} 未push  ↓{} 未pull",
                branch.ahead, branch.behind
            ));
        }
        None => header.push_str("  upstreamなし（未push）"),
    }
    lines.push((header, EMPTY));

    // 変更
    let status = &snapshot.status;
    let open = expanded.contains(&Section::Changes);
    lines.push((
        format!(
            "  {} 変更  staged {} / unstaged {} / untracked {} / conflict {}",
            arrow(open),
            status.count(Area::Staged),
            status.count(Area::Unstaged),
            status.count(Area::Untracked),
            status.count(Area::Conflict),
        ),
        GitLine {
            section: Some(Section::Changes),
            ..EMPTY
        },
    ));
    if open {
        let child = GitLine {
            parent: Some(Section::Changes),
            ..EMPTY
        };
        if status.changes.is_empty() {
            lines.push(("      変更はありません".to_string(), child.clone()));
        }
        for change in &status.changes {
            let area = match change.area {
                Area::Staged => "staged   ",
                Area::Unstaged => "unstaged ",
                Area::Untracked => "untracked",
                Area::Conflict => "conflict ",
            };
            lines.push((
                format!("      {area} {}  {}", change.code, change.path),
                GitLine {
                    file: Some(snapshot.root.join(&change.path)),
                    change: Some(change.clone()),
                    ..child.clone()
                },
            ));
        }
    }

    // ログ
    let open = expanded.contains(&Section::Log);
    let unpushed = snapshot.log.iter().filter(|c| c.unpushed).count();
    lines.push((
        format!(
            "  {} ログ  直近{}件（↑ 未push {}件）",
            arrow(open),
            snapshot.log.len(),
            unpushed
        ),
        GitLine {
            section: Some(Section::Log),
            ..EMPTY
        },
    ));
    if open {
        for commit in &snapshot.log {
            let mark = if commit.unpushed { "↑" } else { " " };
            let mut text = format!(
                "      {mark} {}  {}前  {}",
                &commit.sha[..commit.sha.len().min(7)],
                format_duration(now - commit.time),
                commit.subject
            );
            if !commit.refs.is_empty() {
                text.push_str(&format!("  ({})", commit.refs));
            }
            lines.push((
                text,
                GitLine {
                    parent: Some(Section::Log),
                    commit: Some(commit.sha.clone()),
                    ..EMPTY
                },
            ));
        }
    }

    // Worktree
    let open = expanded.contains(&Section::Worktrees);
    let dirty = snapshot
        .worktrees
        .iter()
        .filter(|w| w.changes.is_some_and(|n| n > 0))
        .count();
    let locked = snapshot.worktrees.iter().filter(|w| w.locked).count();
    lines.push((
        format!(
            "  {} Worktree  {}件（変更あり {dirty} / locked {locked}）",
            arrow(open),
            snapshot.worktrees.len()
        ),
        GitLine {
            section: Some(Section::Worktrees),
            ..EMPTY
        },
    ));
    if open {
        for wt in &snapshot.worktrees {
            let current = if wt.path == snapshot.root { "*" } else { " " };
            let mut text = format!(
                "      {current} {}  {}",
                display_path(&wt.path, home),
                wt.branch.as_deref().unwrap_or("(detached)")
            );
            match wt.changes {
                Some(0) => text.push_str("  clean"),
                Some(n) => text.push_str(&format!("  変更 {n}")),
                None if wt.prunable => text.push_str("  削除済み（prunable）"),
                None => text.push_str("  状態不明"),
            }
            if wt.locked {
                text.push_str("  locked");
            }
            lines.push((
                text,
                GitLine {
                    parent: Some(Section::Worktrees),
                    ..EMPTY
                },
            ));
        }
    }

    // Disk
    if let Some(disk) = &snapshot.disk {
        let warn = if disk.used_percent >= DISK_WARN {
            "⚠ "
        } else {
            ""
        };
        lines.push((
            format!(
                "  {warn}Disk  {} {}% 使用（残り {}）",
                disk.mount,
                disk.used_percent,
                format_size(disk.available_kb)
            ),
            EMPTY,
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_status_reads_branch_and_each_area() {
        let text = "# branch.oid 0123\n\
                    # branch.head feat/x\n\
                    # branch.upstream origin/feat/x\n\
                    # branch.ab +2 -1\n\
                    1 M. N... 100644 100644 100644 aaa bbb src/lib.rs\n\
                    1 .M N... 100644 100644 100644 aaa bbb dir/with space.txt\n\
                    1 MM N... 100644 100644 100644 aaa bbb both.rs\n\
                    2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\told.rs\n\
                    u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict.rs\n\
                    ? notes.md\n";
        let status = parse_status(text);

        assert_eq!(
            status.branch,
            Branch {
                head: Some("feat/x".to_string()),
                upstream: Some("origin/feat/x".to_string()),
                ahead: 2,
                behind: 1,
            }
        );
        assert_eq!(status.count(Area::Staged), 3);
        assert_eq!(status.count(Area::Unstaged), 2);
        assert_eq!(status.count(Area::Untracked), 1);
        assert_eq!(status.count(Area::Conflict), 1);
        assert!(
            status
                .changes
                .iter()
                .any(|c| c.path == "dir/with space.txt")
        );
        assert!(
            status.changes.iter().any(|c| c.path == "new.rs"
                && c.code == 'R'
                && c.orig.as_deref() == Some("old.rs"))
        );
        assert!(status.changes.iter().any(|c| c.path == "conflict.rs"));
    }

    #[test]
    fn diff_sides_choose_versions_by_area_and_code() {
        let root = Path::new("/r");
        let change = |area, code, orig: Option<&str>| Change {
            area,
            code,
            path: "src/a.rs".to_string(),
            orig: orig.map(str::to_string),
        };
        assert_eq!(
            diff_sides(root, &change(Area::Staged, 'M', None)),
            Some((
                Side::Rev("HEAD:src/a.rs".to_string()),
                Side::Rev(":src/a.rs".to_string())
            ))
        );
        assert_eq!(
            diff_sides(root, &change(Area::Staged, 'A', None)),
            Some((Side::Empty, Side::Rev(":src/a.rs".to_string())))
        );
        assert_eq!(
            diff_sides(root, &change(Area::Staged, 'R', Some("old.rs"))).map(|s| s.0),
            Some(Side::Rev("HEAD:old.rs".to_string()))
        );
        assert_eq!(
            diff_sides(root, &change(Area::Staged, 'D', None)).map(|s| s.1),
            Some(Side::Empty)
        );
        assert_eq!(
            diff_sides(root, &change(Area::Unstaged, 'M', None)),
            Some((
                Side::Rev(":src/a.rs".to_string()),
                Side::File(PathBuf::from("/r/src/a.rs"))
            ))
        );
        assert_eq!(
            diff_sides(root, &change(Area::Unstaged, 'D', None)).map(|s| s.1),
            Some(Side::Empty)
        );
        assert_eq!(diff_sides(root, &change(Area::Untracked, '?', None)), None);
        assert_eq!(diff_sides(root, &change(Area::Conflict, 'U', None)), None);
    }

    #[test]
    fn parse_status_handles_detached_head_without_upstream() {
        let status = parse_status("# branch.oid 0123\n# branch.head (detached)\n");
        assert_eq!(status.branch, Branch::default());
    }

    #[test]
    fn parse_log_marks_unpushed_commits() {
        let text = "aaaaaaaaaa\u{1f}100\u{1f}first\u{1f}HEAD -> feat/x\n\
                    bbbbbbbbbb\u{1f}50\u{1f}second\u{1f}\n";
        let unpushed = HashSet::from(["aaaaaaaaaa".to_string()]);
        let log = parse_log(text, &unpushed);
        assert_eq!(log.len(), 2);
        assert!(log[0].unpushed);
        assert_eq!(log[0].refs, "HEAD -> feat/x");
        assert!(!log[1].unpushed);
    }

    #[test]
    fn parse_worktrees_reads_branch_lock_and_prunable() {
        let text = "worktree /work/repo\nHEAD 111\nbranch refs/heads/main\n\n\
                    worktree /work/repo-feat\nHEAD 222\nbranch refs/heads/feat/x\nlocked\n\n\
                    worktree /gone\nHEAD 333\ndetached\nprunable gitdir file points to non-existent location\n";
        let worktrees = parse_worktrees(text);
        assert_eq!(worktrees.len(), 3);
        assert_eq!(worktrees[0].branch.as_deref(), Some("main"));
        assert!(worktrees[1].locked);
        assert_eq!(worktrees[1].branch.as_deref(), Some("feat/x"));
        assert!(worktrees[2].prunable);
        assert_eq!(worktrees[2].branch, None);
    }

    #[test]
    fn parse_df_and_format_size() {
        let text = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                    /dev/x 1000000 620000 125829120 62% /home\n";
        assert_eq!(
            parse_df(text),
            Some(Disk {
                mount: "/home".to_string(),
                used_percent: 62,
                available_kb: 125_829_120,
            })
        );
        assert_eq!(format_size(125_829_120), "120G");
        assert_eq!(format_size(1_572_864), "1.5G");
        assert_eq!(format_size(512), "512K");
        assert_eq!(parse_df("header only\n"), None);
    }

    #[test]
    fn render_shows_summary_and_expanded_sections() {
        let snapshot = Snapshot {
            root: PathBuf::from("/home/user/repo"),
            status: parse_status(
                "# branch.head feat/x\n# branch.upstream origin/feat/x\n# branch.ab +1 -0\n\
                 1 M. N... 100644 100644 100644 aaa bbb src/lib.rs\n",
            ),
            log: vec![Commit {
                sha: "abcdef1234".to_string(),
                time: 0,
                subject: "add feature".to_string(),
                refs: String::new(),
                unpushed: true,
            }],
            worktrees: vec![
                Worktree {
                    path: PathBuf::from("/home/user/repo"),
                    branch: Some("feat/x".to_string()),
                    changes: Some(1),
                    ..Worktree::default()
                },
                Worktree {
                    path: PathBuf::from("/srv/other"),
                    branch: Some("main".to_string()),
                    locked: true,
                    changes: Some(0),
                    ..Worktree::default()
                },
            ],
            disk: Some(Disk {
                mount: "/home".to_string(),
                used_percent: 93,
                available_kb: 1_048_576,
            }),
        };
        let expanded = HashSet::from([Section::Changes, Section::Log, Section::Worktrees]);
        let lines = render(
            &GitState::Loaded(Box::new(snapshot)),
            &expanded,
            3_720,
            Some(std::path::Path::new("/home/user")),
        );
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();

        assert_eq!(text[0], "Git  feat/x → origin/feat/x  ↑1 未push  ↓0 未pull");
        assert_eq!(
            text[1],
            "  ▾ 変更  staged 1 / unstaged 0 / untracked 0 / conflict 0"
        );
        assert_eq!(text[2], "      staged    M  src/lib.rs");
        assert_eq!(
            lines[2].1.file.as_deref(),
            Some(std::path::Path::new("/home/user/repo/src/lib.rs"))
        );
        assert_eq!(text[3], "  ▾ ログ  直近1件（↑ 未push 1件）");
        assert_eq!(text[4], "      ↑ abcdef1  1時間02分前  add feature");
        assert_eq!(text[5], "  ▾ Worktree  2件（変更あり 1 / locked 1）");
        assert_eq!(text[6], "      * ~/repo  feat/x  変更 1");
        assert_eq!(text[7], "        /srv/other  main  clean  locked");
        assert_eq!(text[8], "  ⚠ Disk  /home 93% 使用（残り 1.0G）");
        assert_eq!(lines[4].1.parent, Some(Section::Log));
    }

    #[test]
    fn render_without_upstream_and_collapsed() {
        let snapshot = Snapshot {
            status: parse_status("# branch.head topic\n"),
            ..Snapshot::default()
        };
        let lines = render(
            &GitState::Loaded(Box::new(snapshot)),
            &HashSet::new(),
            0,
            None,
        );
        assert_eq!(lines[0].0, "Git  topic  upstreamなし（未push）");
        assert_eq!(lines[1].1.section, Some(Section::Changes));
        assert_eq!(lines.len(), 4);
    }
}
