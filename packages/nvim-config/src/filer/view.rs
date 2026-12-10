//! ディレクトリbufferの各行の文字列と装飾を作る。Neovim APIは使わない。
//!
//! 行の文字列は`/{id} {名前}`で、ディレクトリは名前の末尾に`/`を付ける。`/{id} `はconcealで
//! 隠し、アイコン・permission・大きさは名前の前にinlineの仮想テキストとして出す。
//! 行に残るのはIDと名前だけなので、IDから元の項目を引ける。

use super::icons::{self, Icon};
use super::listing::{self, Entry, Kind};

pub const PERMISSION_HL: &str = "FilerPermission";
pub const SIZE_HL: &str = "FilerSize";
pub const LINK_HL: &str = "FilerLink";
pub const LINK_TARGET_HL: &str = "FilerLinkTarget";
pub const DIR_HL: &str = "Directory";

/// 1行の内容と装飾。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub line: String,
    /// 隠す`/{id} `のbyte長。名前はここから始まる。
    pub prefix: usize,
    pub icon: Icon,
    /// 名前の前に出す列（文字列とhighlight group）。
    pub columns: Vec<(String, &'static str)>,
    /// 名前のhighlight group。
    pub name_hl: Option<&'static str>,
    /// 行末に出す文字列（symlinkのリンク先）。
    pub eol: Option<String>,
}

/// 項目ごとの行。`ids`は`entries`と同じ並び。
pub fn rows(entries: &[Entry], ids: &[u64]) -> Vec<Row> {
    let sizes: Vec<String> = entries
        .iter()
        .map(|e| match (&e.kind, e.size) {
            (Kind::File, Some(size)) => listing::human_size(size),
            _ => String::new(),
        })
        .collect();
    let width = sizes.iter().map(String::len).max().unwrap_or(0);

    entries
        .iter()
        .zip(ids)
        .zip(sizes)
        .map(|((entry, id), size)| {
            let prefix = format!("/{id} ");
            let suffix = if entry.is_dir() { "/" } else { "" };
            let permissions = entry
                .mode
                .map_or_else(|| "?".repeat(9), listing::permissions);
            let (name_hl, eol) = match &entry.kind {
                Kind::Directory => (Some(DIR_HL), None),
                Kind::Link { target, .. } => (
                    Some(LINK_HL),
                    Some(format!("-> {}", target.to_string_lossy())),
                ),
                Kind::File => (None, None),
            };
            Row {
                line: format!("{prefix}{}{suffix}", entry.name),
                prefix: prefix.len(),
                icon: icons::icon(&entry.name, entry.is_dir()),
                columns: vec![
                    (format!("{permissions} "), PERMISSION_HL),
                    (format!("{size:>width$} "), SIZE_HL),
                ],
                name_hl,
                eol,
            }
        })
        .collect()
}

/// 行の先頭の`/{id} `からIDを読み、IDと名前の開始位置（byte）を返す。
pub fn parse_id(line: &str) -> Option<(u64, usize)> {
    let rest = line.strip_prefix('/')?;
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    if digits == 0 || rest.as_bytes()[digits] != b' ' {
        return None;
    }
    let id = rest[..digits].parse().ok()?;
    Some((id, 1 + digits + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(name: &str, kind: Kind, size: Option<u64>) -> Entry {
        Entry {
            name: name.to_string(),
            kind,
            mode: Some(0o644),
            size,
        }
    }

    #[test]
    fn rows_hold_id_and_name_with_aligned_columns() {
        let entries = [
            entry("src", Kind::Directory, None),
            entry("a.rs", Kind::File, Some(12)),
            entry("big", Kind::File, Some(5000)),
            entry(
                "link",
                Kind::Link {
                    target: PathBuf::from("src"),
                    to_dir: true,
                },
                Some(3),
            ),
        ];
        let rows = rows(&entries, &[7, 8, 9, 10]);
        let lines: Vec<&str> = rows.iter().map(|r| r.line.as_str()).collect();
        assert_eq!(lines, ["/7 src/", "/8 a.rs", "/9 big", "/10 link/"]);
        assert_eq!(rows[3].prefix, 4);
        assert_eq!(rows[0].name_hl, Some(DIR_HL));
        assert_eq!(rows[3].eol.as_deref(), Some("-> src"));
        let sizes: Vec<&str> = rows.iter().map(|r| r.columns[1].0.as_str()).collect();
        assert_eq!(sizes, ["     ", "  12 ", "4.9k ", "     "]);
        assert_eq!(rows[1].columns[0].0, "rw-r--r-- ");
    }

    #[test]
    fn parse_id_reads_prefix_only() {
        assert_eq!(parse_id("/12 name"), Some((12, 4)));
        assert_eq!(parse_id("/12 "), Some((12, 4)));
        assert_eq!(parse_id("/x name"), None);
        assert_eq!(parse_id("12 name"), None);
        assert_eq!(parse_id("/12name"), None);
        assert_eq!(parse_id("/12"), None);
        assert_eq!(parse_id(""), None);
    }
}
