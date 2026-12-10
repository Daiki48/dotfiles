//! ディレクトリの中身を読み、表示する順に並べる。Neovim APIは使わない。

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// ディレクトリの1項目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    /// permissionの下位9bit（`rwxrwxrwx`）。読めなければ`None`。
    pub mode: Option<u32>,
    /// ファイルの大きさ（byte）。ディレクトリでは`None`。
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    /// symlink。`to_dir`はリンク先がディレクトリか。
    Link {
        target: PathBuf,
        to_dir: bool,
    },
}

impl Entry {
    /// ディレクトリとして開くか（ディレクトリへのsymlinkを含む）。
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Directory | Kind::Link { to_dir: true, .. })
    }

    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.')
    }
}

/// `dir`の中身を、ディレクトリを先に、名前の自然順（数字は数として比べる）で返す。
/// `show_hidden`がfalseなら`.`で始まる項目を除く。UTF-8で表せない名前は除く。
pub fn read(dir: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(item.path()) else {
            continue;
        };
        let kind = if meta.file_type().is_symlink() {
            Kind::Link {
                target: fs::read_link(item.path()).unwrap_or_default(),
                to_dir: item.path().is_dir(),
            }
        } else if meta.is_dir() {
            Kind::Directory
        } else {
            Kind::File
        };
        let size = (!meta.is_dir()).then_some(meta.len());
        let entry = Entry {
            name,
            kind,
            mode: Some(meta.permissions().mode() & 0o777),
            size,
        };
        if show_hidden || !entry.is_hidden() {
            entries.push(entry);
        }
    }
    entries.sort_by(compare);
    Ok(entries)
}

/// ディレクトリを先に、名前の自然順で並べる。
fn compare(a: &Entry, b: &Entry) -> Ordering {
    b.is_dir()
        .cmp(&a.is_dir())
        .then_with(|| natural_cmp(&a.name, &b.name))
}

/// 数字の並びを数として比べる（`file2` < `file10`）。大文字小文字は区別する。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        match (a.chars().next(), b.chars().next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (da, ra) = split_digits(a);
                let (db, rb) = split_digits(b);
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let ord = ta
                    .len()
                    .cmp(&tb.len())
                    .then_with(|| ta.cmp(tb))
                    // 値が同じなら、0の多いほうを後にする。
                    .then_with(|| da.len().cmp(&db.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
                (a, b) = (ra, rb);
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                (a, b) = (&a[x.len_utf8()..], &b[y.len_utf8()..]);
            }
        }
    }
}

fn split_digits(s: &str) -> (&str, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s.split_at(end)
}

/// `rwxr-xr-x`の形。
pub fn permissions(mode: u32) -> String {
    let mut out = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 0o7;
        out.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        out.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        out.push(if bits & 0o1 != 0 { 'x' } else { '-' });
    }
    out
}

/// 人が読む大きさ（`123`、`4.0k`、`12M`）。
pub fn human_size(size: u64) -> String {
    const UNITS: [&str; 5] = ["k", "M", "G", "T", "P"];
    if size < 1024 {
        return size.to_string();
    }
    let mut value = size as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1}{}", UNITS[unit])
    } else {
        format!("{value:.0}{}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_compares_numbers_by_value() {
        let mut names = vec!["file10", "file2", "file1", "File3", "file02", "a"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["File3", "a", "file1", "file2", "file02", "file10"]);
        assert_eq!(natural_cmp("x", "x"), Ordering::Equal);
        assert_eq!(natural_cmp("あ1", "あ01"), Ordering::Less);
    }

    #[test]
    fn formats_permissions_and_sizes() {
        assert_eq!(permissions(0o755), "rwxr-xr-x");
        assert_eq!(permissions(0o640), "rw-r-----");
        assert_eq!(human_size(0), "0");
        assert_eq!(human_size(1023), "1023");
        assert_eq!(human_size(4096), "4.0k");
        assert_eq!(human_size(15 * 1024 * 1024), "15M");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0G");
    }

    #[test]
    fn reads_directories_first_and_hides_dotfiles_on_request() {
        let root = std::env::temp_dir().join(format!("nvim-config-filer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("b10.txt"), "hello").unwrap();
        fs::write(root.join("b9.txt"), "").unwrap();
        fs::write(root.join(".env"), "").unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), root.join("broken")).unwrap();

        let all = read(&root, true).unwrap();
        let visible = read(&root, false).unwrap();
        fs::remove_dir_all(&root).unwrap();

        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [".git", "link", "src", ".env", "b9.txt", "b10.txt", "broken"]
        );
        assert!(all[1].is_dir());
        assert!(matches!(all[6].kind, Kind::Link { to_dir: false, .. }));
        assert_eq!(all[5].size, Some(5));
        assert_eq!(all[2].size, None);
        let names: Vec<&str> = visible.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["link", "src", "b9.txt", "b10.txt", "broken"]);
    }
}
