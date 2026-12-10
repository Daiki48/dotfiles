//! 項目のアイコンと色を選ぶ。Neovim APIは使わない。

use super::icon_table::{BY_EXTENSION, BY_NAME};

/// アイコンと、その色の付け方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Icon {
    pub glyph: &'static str,
    pub color: Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// `#RRGGBB`。
    Hex(&'static str),
    /// 既存のhighlight group。
    Group(&'static str),
}

const DIRECTORY: Icon = Icon {
    glyph: "\u{e5ff}",
    color: Color::Group("Directory"),
};

const DEFAULT: Icon = Icon {
    glyph: "\u{f0f6}",
    color: Color::Hex("#6D8086"),
};

/// `name`の項目のアイコン。ファイル名、長い拡張子（`.tar.gz`の`tar.gz`は無いので`gz`）の順に探す。
pub fn icon(name: &str, is_dir: bool) -> Icon {
    if is_dir {
        return DIRECTORY;
    }
    let lower = name.to_lowercase();
    let lookup = |table: &[(&'static str, &'static str, &'static str)], key: &str| {
        table
            .binary_search_by(|(k, _, _)| (*k).cmp(key))
            .ok()
            .map(|i| Icon {
                glyph: table[i].1,
                color: Color::Hex(table[i].2),
            })
    };
    if let Some(icon) = lookup(BY_NAME, &lower) {
        return icon;
    }
    // `a.b.c`なら`b.c`、`c`の順に試す。先頭の`.`だけのもの（`.bashrc`）は拡張子とみなさない。
    let mut rest = lower.trim_start_matches('.');
    while let Some((_, ext)) = rest.split_once('.') {
        if let Some(icon) = lookup(BY_EXTENSION, ext) {
            return icon;
        }
        rest = ext;
    }
    DEFAULT
}

/// 色ごとのhighlight groupの名前。
pub fn group(color: Color) -> String {
    match color {
        Color::Hex(hex) => format!("FilerIcon{}", hex.trim_start_matches('#').to_uppercase()),
        Color::Group(group) => group.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_sorted_for_binary_search() {
        for table in [BY_EXTENSION, BY_NAME] {
            assert!(table.windows(2).all(|w| w[0].0 < w[1].0));
            assert!(table.iter().all(|(k, _, _)| *k == k.to_lowercase()));
        }
    }

    #[test]
    fn picks_by_name_then_extension_then_default() {
        assert_eq!(icon("src", true), DIRECTORY);
        let rust = icon("main.rs", false);
        assert_eq!(rust.color, Color::Hex("#DEA584"));
        assert_eq!(icon("MAIN.RS", false), rust);
        assert_ne!(icon("Makefile", false), DEFAULT);
        assert_eq!(icon(".gitignore", false), icon(".GITIGNORE", false));
        assert_ne!(icon(".gitignore", false), DEFAULT);
        assert_eq!(icon("archive.tar.gz", false), icon("x.gz", false));
        assert_eq!(icon("noext", false), DEFAULT);
        assert_eq!(icon(".hidden", false), DEFAULT);
        assert_eq!(group(Color::Hex("#dea584")), "FilerIconDEA584");
        assert_eq!(group(Color::Group("Directory")), "Directory");
    }
}
