//! 編集されたディレクトリbufferの行から、ファイル操作の計画を作る。Neovim APIは使わない。
//!
//! 行の`/{id} `で元の項目を引き、IDの出方で操作を決める。
//! - IDの無い行は作成。名前に`/`を含めると途中のディレクトリも作り、末尾が`/`ならディレクトリ。
//! - 元のbufferから消え、どこにも無いIDは削除。
//! - 元のディレクトリで名前が変わった、または別のディレクトリのbufferへ移ったIDは移動。
//! - 元の場所に残ったまま（または元のbufferが編集されていないまま）別の場所に現れたIDはコピー。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::view;

/// 1つのファイル操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Create {
        path: PathBuf,
        dir: bool,
    },
    Delete {
        path: PathBuf,
        dir: bool,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        dir: bool,
    },
    Copy {
        from: PathBuf,
        to: PathBuf,
        dir: bool,
    },
}

impl Action {
    /// 操作で新しく現れるパス。
    fn target(&self) -> Option<&Path> {
        match self {
            Action::Create { path, .. } => Some(path),
            Action::Move { to, .. } | Action::Copy { to, .. } => Some(to),
            Action::Delete { .. } => None,
        }
    }
}

/// 編集されたディレクトリbuffer。
pub struct Edited<'a> {
    pub dir: &'a Path,
    /// 最後に描いたときの行のID。
    pub original: &'a [u64],
    pub lines: &'a [String],
}

/// IDの元の項目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub dir: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

impl Source {
    fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
}

/// 編集された行の1つ。
struct Line {
    id: Option<u64>,
    name: String,
    is_dir: bool,
}

/// 行を読む。空の行は`None`。
fn parse(line: &str) -> Option<Line> {
    let (id, name) = match view::parse_id(line) {
        Some((id, start)) => (Some(id), &line[start..]),
        None => (None, line),
    };
    if name.trim().is_empty() {
        return None;
    }
    let is_dir = name.ends_with('/');
    Some(Line {
        id,
        name: name.trim_end_matches('/').to_string(),
        is_dir,
    })
}

/// 名前として使えるか確かめる。`nested`なら途中に`/`を含めてよい（作成のとき）。
fn check_name(name: &str, nested: bool) -> Result<(), String> {
    let parts: Vec<&str> = name.split('/').collect();
    if (!nested && parts.len() > 1)
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(format!("使えない名前です: {name}"));
    }
    Ok(())
}

/// 編集されたbufferから操作を作り、実行できる順に並べる。
/// `known`はIDの元の項目、`exists`は今そのパスに何かがあるか。
pub fn plan(
    edited: &[Edited],
    known: &dyn Fn(u64) -> Option<Source>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Vec<Action>, String> {
    // 編集されたbufferが表示しているディレクトリ（IDが元の場所に残るかの判断に使う）。
    let edited_dirs: HashSet<&Path> = edited.iter().map(|e| e.dir).collect();
    let mut creates = Vec::new();
    // IDごとの出現（ディレクトリ・名前・ディレクトリか）。最初に現れた順。
    let mut seen: HashMap<u64, Vec<(PathBuf, String, bool)>> = HashMap::new();
    let mut ids: Vec<u64> = Vec::new();

    for buffer in edited {
        for line in buffer.lines.iter().filter_map(|l| parse(l)) {
            match line.id {
                None => {
                    check_name(&line.name, true)?;
                    creates.push(Action::Create {
                        path: buffer.dir.join(&line.name),
                        dir: line.is_dir,
                    });
                }
                Some(id) => {
                    check_name(&line.name, false)?;
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                    seen.entry(id).or_default().push((
                        buffer.dir.to_path_buf(),
                        line.name,
                        line.is_dir,
                    ));
                }
            }
        }
        for &id in buffer.original {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }

    // 編集後に同じパスを指す行が2つあれば、どちらを残すか決められない。
    let mut occupied = HashSet::new();
    let lines = seen
        .values()
        .flatten()
        .map(|(dir, name, _)| dir.join(name))
        .chain(
            creates
                .iter()
                .filter_map(|a| a.target().map(Path::to_path_buf)),
        );
    for path in lines {
        if !occupied.insert(path.clone()) {
            return Err(format!("同じ名前が重なっています: {}", path.display()));
        }
    }

    let mut copies = Vec::new();
    let mut moves = Vec::new();
    let mut deletes = Vec::new();
    for id in ids {
        let source =
            known(id).ok_or_else(|| format!("元の項目が分からない行があります（ID {id}）"))?;
        let from = source.path();
        let places = seen.remove(&id).unwrap_or_default();
        for (_, name, is_dir) in &places {
            if *is_dir != source.is_dir {
                return Err(format!(
                    "ファイルとディレクトリは入れ替えられません: {}",
                    name
                ));
            }
        }
        let stays_here = places
            .iter()
            .any(|(dir, name, _)| *dir == source.dir && *name == source.name);
        // 元のbufferが編集されていなければ、元の項目はそのまま残る。
        let kept = stays_here || !edited_dirs.contains(source.dir.as_path());
        let targets: Vec<PathBuf> = places
            .iter()
            .map(|(dir, name, _)| dir.join(name))
            .filter(|to| *to != from)
            .collect();
        match (kept, targets.split_first()) {
            (false, None) => deletes.push(Action::Delete {
                path: from,
                dir: source.is_dir,
            }),
            (true, _) | (false, Some(_)) => {
                let mut rest = targets.as_slice();
                if !kept && let Some((first, others)) = targets.split_first() {
                    moves.push(Action::Move {
                        from: from.clone(),
                        to: first.clone(),
                        dir: source.is_dir,
                    });
                    rest = others;
                }
                for to in rest {
                    copies.push(Action::Copy {
                        from: from.clone(),
                        to: to.clone(),
                        dir: source.is_dir,
                    });
                }
            }
        }
    }

    check_targets(&creates, &copies, &moves, &deletes, exists)?;
    order(creates, copies, moves, deletes)
}

/// 行き先が重ならず、空いている（または移動・削除で空く）ことを確かめる。
fn check_targets(
    creates: &[Action],
    copies: &[Action],
    moves: &[Action],
    deletes: &[Action],
    exists: &dyn Fn(&Path) -> bool,
) -> Result<(), String> {
    let freed: HashSet<&Path> = moves
        .iter()
        .filter_map(|a| match a {
            Action::Move { from, .. } => Some(from.as_path()),
            _ => None,
        })
        .chain(deletes.iter().filter_map(|a| match a {
            Action::Delete { path, .. } => Some(path.as_path()),
            _ => None,
        }))
        .collect();
    let mut targets = HashSet::new();
    for action in creates.iter().chain(copies).chain(moves) {
        let Some(target) = action.target() else {
            continue;
        };
        if !targets.insert(target) {
            return Err(format!("同じ名前が重なっています: {}", target.display()));
        }
        if exists(target) && !freed.contains(target) {
            return Err(format!("既にあります: {}", target.display()));
        }
    }
    Ok(())
}

/// 実行する順に並べる。
/// 1. 行き先が空いているコピー（移動・削除で元が変わる前に写す）
/// 2. 移動。他の移動の元へ向かうものは後にし、深い元から先に動かす。行き先を削除するものは直前に削除する。
/// 3. 残りの削除
/// 4. 行き先が空いてからのコピーと作成（浅いパスから）
fn order(
    creates: Vec<Action>,
    copies: Vec<Action>,
    moves: Vec<Action>,
    deletes: Vec<Action>,
) -> Result<Vec<Action>, String> {
    let freed: HashSet<PathBuf> = moves
        .iter()
        .chain(&deletes)
        .filter_map(|a| match a {
            Action::Move { from, .. } => Some(from.clone()),
            Action::Delete { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    let (early_copies, late_copies): (Vec<Action>, Vec<Action>) = copies
        .into_iter()
        .partition(|a| a.target().is_none_or(|t| !freed.contains(t)));

    let mut out = early_copies;
    let mut deletes = deletes;
    let mut pending = moves;
    while !pending.is_empty() {
        let sources: HashSet<PathBuf> = pending
            .iter()
            .filter_map(|a| match a {
                Action::Move { from, .. } => Some(from.clone()),
                _ => None,
            })
            .collect();
        // 行き先が他の移動の元になっていないもののうち、元が最も深いもの。
        let next = pending
            .iter()
            .enumerate()
            .filter(|(_, a)| a.target().is_none_or(|t| !sources.contains(t)))
            .max_by_key(|(_, a)| match a {
                Action::Move { from, .. } => from.components().count(),
                _ => 0,
            })
            .map(|(i, _)| i)
            .ok_or(
                "名前の入れ替え（循環する移動）はできません。いったん別の名前を経由してください",
            )?;
        let action = pending.remove(next);
        if let Some(target) = action.target()
            && let Some(i) = deletes
                .iter()
                .position(|d| matches!(d, Action::Delete { path, .. } if path == target))
        {
            out.push(deletes.remove(i));
        }
        out.push(action);
    }
    out.extend(deletes);

    let mut late: Vec<Action> = late_copies.into_iter().chain(creates).collect();
    late.sort_by_key(|a| a.target().map_or(0, |t| t.components().count()));
    out.extend(late);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// `/r`に`a.txt`（1）、`b.txt`（2）、`src/`（3）、`/r/src`に`x.rs`（4）がある。
    fn known(id: u64) -> Option<Source> {
        let (dir, name, is_dir) = match id {
            1 => ("/r", "a.txt", false),
            2 => ("/r", "b.txt", false),
            3 => ("/r", "src", true),
            4 => ("/r/src", "x.rs", false),
            _ => return None,
        };
        Some(Source {
            dir: p(dir),
            name: name.to_string(),
            is_dir,
        })
    }

    fn exists(path: &Path) -> bool {
        // `.hidden`は隠しファイルを表示していないため行に無い。
        [
            "/r/a.txt",
            "/r/b.txt",
            "/r/src",
            "/r/src/x.rs",
            "/r/.hidden",
        ]
        .iter()
        .any(|e| Path::new(e) == path)
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    const ROOT: [u64; 3] = [1, 2, 3];
    const SRC: [u64; 1] = [4];

    fn run(root: Option<&[&str]>, src: Option<&[&str]>) -> Result<Vec<Action>, String> {
        let root_lines = root.map(lines);
        let src_lines = src.map(lines);
        let mut edited = Vec::new();
        if let Some(lines) = &root_lines {
            edited.push(Edited {
                dir: Path::new("/r"),
                original: &ROOT,
                lines,
            });
        }
        if let Some(lines) = &src_lines {
            edited.push(Edited {
                dir: Path::new("/r/src"),
                original: &SRC,
                lines,
            });
        }
        plan(&edited, &known, &exists)
    }

    #[test]
    fn unchanged_buffer_has_no_actions() {
        assert_eq!(
            run(Some(&["/1 a.txt", "/2 b.txt", "/3 src/", ""]), None),
            Ok(vec![])
        );
    }

    #[test]
    fn create_rename_delete_in_one_directory() {
        let actions = run(Some(&["/1 c.txt", "/3 src/", "new/deep.txt", "dir/"]), None).unwrap();
        assert_eq!(
            actions,
            [
                Action::Move {
                    from: p("/r/a.txt"),
                    to: p("/r/c.txt"),
                    dir: false
                },
                Action::Delete {
                    path: p("/r/b.txt"),
                    dir: false
                },
                Action::Create {
                    path: p("/r/dir"),
                    dir: true
                },
                Action::Create {
                    path: p("/r/new/deep.txt"),
                    dir: false
                },
            ]
        );
    }

    #[test]
    fn moving_between_buffers_and_copying() {
        // a.txtをsrcへ移し、b.txtはsrcにも写す。x.rsはルートへ移す。
        let actions = run(
            Some(&["/2 b.txt", "/3 src/", "/4 x.rs"]),
            Some(&["/1 a.txt", "/2 b.txt"]),
        )
        .unwrap();
        assert_eq!(
            actions,
            [
                Action::Copy {
                    from: p("/r/b.txt"),
                    to: p("/r/src/b.txt"),
                    dir: false
                },
                // 深い元から先に動かす。
                Action::Move {
                    from: p("/r/src/x.rs"),
                    to: p("/r/x.rs"),
                    dir: false
                },
                Action::Move {
                    from: p("/r/a.txt"),
                    to: p("/r/src/a.txt"),
                    dir: false
                },
            ]
        );
    }

    #[test]
    fn pasting_from_unedited_buffer_is_copy() {
        // ルートのbufferは編集していない（元の場所に残る）ので、srcへのa.txtはコピー。
        let actions = run(None, Some(&["/4 x.rs", "/1 a.txt"])).unwrap();
        assert_eq!(
            actions,
            [Action::Copy {
                from: p("/r/a.txt"),
                to: p("/r/src/a.txt"),
                dir: false
            }]
        );
    }

    #[test]
    fn duplicated_line_is_copy_and_moved_dir_keeps_inner_rename_first() {
        let actions = run(
            Some(&["/1 a.txt", "/1 a2.txt", "/2 b.txt", "/3 lib/"]),
            Some(&["/4 y.rs"]),
        )
        .unwrap();
        assert_eq!(
            actions,
            [
                Action::Copy {
                    from: p("/r/a.txt"),
                    to: p("/r/a2.txt"),
                    dir: false
                },
                Action::Move {
                    from: p("/r/src/x.rs"),
                    to: p("/r/src/y.rs"),
                    dir: false
                },
                Action::Move {
                    from: p("/r/src"),
                    to: p("/r/lib"),
                    dir: true
                },
            ]
        );
    }

    #[test]
    fn chained_rename_and_replacing_deleted_name() {
        // a→b、b→c の順では上書きになるので、b→c を先にする。
        let chained = run(Some(&["/1 b.txt", "/2 c.txt", "/3 src/"]), None).unwrap();
        assert_eq!(
            chained,
            [
                Action::Move {
                    from: p("/r/b.txt"),
                    to: p("/r/c.txt"),
                    dir: false
                },
                Action::Move {
                    from: p("/r/a.txt"),
                    to: p("/r/b.txt"),
                    dir: false
                },
            ]
        );
        // b.txtを消してa.txtをb.txtにする：削除を先にする。
        let replaced = run(Some(&["/1 b.txt", "/3 src/"]), None).unwrap();
        assert_eq!(
            replaced,
            [
                Action::Delete {
                    path: p("/r/b.txt"),
                    dir: false
                },
                Action::Move {
                    from: p("/r/a.txt"),
                    to: p("/r/b.txt"),
                    dir: false
                },
            ]
        );
    }

    #[test]
    fn rejects_conflicts_and_bad_names() {
        let swap = run(Some(&["/1 b.txt", "/2 a.txt", "/3 src/"]), None);
        assert!(swap.unwrap_err().contains("入れ替え"));
        let shown = run(Some(&["/1 a.txt", "/2 b.txt", "/3 src/", "a.txt"]), None);
        assert!(shown.unwrap_err().contains("重なって"));
        let exists = run(Some(&["/1 a.txt", "/2 b.txt", "/3 src/", ".hidden"]), None);
        assert!(exists.unwrap_err().contains("既にあります"));
        let twice = run(Some(&["/1 a.txt", "/2 b.txt", "/3 src/", "n", "n"]), None);
        assert!(twice.unwrap_err().contains("重なって"));
        // `yyp`で同じ行を複製したまま保存した。
        let pasted = run(Some(&["/1 a.txt", "/1 a.txt", "/2 b.txt", "/3 src/"]), None);
        assert!(pasted.unwrap_err().contains("重なって"));
        let renamed_onto = run(Some(&["/1 b.txt", "/2 b.txt", "/3 src/"]), None);
        assert!(renamed_onto.unwrap_err().contains("重なって"));
        let kind = run(Some(&["/1 a.txt/", "/2 b.txt", "/3 src/"]), None);
        assert!(kind.unwrap_err().contains("入れ替えられません"));
        for bad in ["/1 x/y", "..", "a//b", "/1 ."] {
            let result = run(Some(&[bad, "/2 b.txt", "/3 src/"]), None);
            assert!(result.unwrap_err().contains("使えない名前"), "{bad}");
        }
        let unknown = run(Some(&["/1 a.txt", "/2 b.txt", "/3 src/", "/99 z"]), None);
        assert!(unknown.unwrap_err().contains("ID 99"));
    }
}
