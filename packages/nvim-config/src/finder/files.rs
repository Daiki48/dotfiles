//! ディレクトリ以下のファイルを列挙する。Neovim APIは使わないので、別スレッドで動かせる。

use std::path::Path;

use ignore::WalkBuilder;

/// `root`以下のファイルを、`root`からの相対パスで返す。
/// 隠しファイルも含めるが、`.git`ディレクトリと`.gitignore`・`.ignore`で除外されたものは含めない。
/// symlinkは辿らずに1件として数える。UTF-8で表せないパスは除く。
pub fn list(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walk.flatten() {
        let is_file = entry
            .file_type()
            .is_some_and(|t| t.is_file() || t.is_symlink());
        if !is_file {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        if let Some(path) = relative.to_str() {
            files.push(path.to_string());
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lists_files_with_hidden_but_without_git_and_ignored() {
        let root = std::env::temp_dir().join(format!("nvim-config-finder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["src", ".config", ".git", "target"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (path, body) in [
            ("src/main.rs", ""),
            (".config/init.lua", ""),
            (".git/HEAD", ""),
            ("target/out", ""),
            ("notes.tmp", ""),
            (".gitignore", "target/\n"),
            (".ignore", "*.tmp\n"),
        ] {
            fs::write(root.join(path), body).unwrap();
        }

        let files = list(&root);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(
            files,
            [".config/init.lua", ".gitignore", ".ignore", "src/main.rs"]
        );
    }
}
