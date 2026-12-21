use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, path::Path, process::Stdio};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    pub(super) source: bool,
    pub(super) tests: bool,
    pub(super) docs: bool,
    pub(super) other: bool,
    pub(super) generated: bool,
}

impl Changes {
    pub(super) fn progress(self) -> bool {
        self.source || self.tests || self.docs || self.other
    }
}
#[derive(Clone, Debug, Default)]
pub(super) struct Snapshot {
    files: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Snapshot {
    pub(super) fn read(dir: &Path) -> Result<Self> {
        // パスをシェル展開せず、通常ファイルはまとめてハッシュ化する。
        // リンクは辿らず、改行を含む名前も扱えるよう NUL で区切る。
        let script = r#"
find . ! -path ./.git -type f -exec sha256sum -z -- {} +
printf '\0'
find . ! -path ./.git -type l -printf '%p\0%l\0'
"#;
        let output = super::sandbox::project(dir)?
            .args([
                "--remount-ro",
                "/work",
                "/bin/bash",
                "-euo",
                "pipefail",
                "-c",
                script,
            ])
            .stderr(Stdio::null())
            .output()?;
        ensure!(output.status.success(), "隔離内で変更を確認できません");
        let mut fields = output
            .stdout
            .strip_suffix(&[0])
            .context("変更一覧が不完全です")?
            .split(|b| *b == 0);
        let mut files = BTreeMap::new();
        for record in fields.by_ref() {
            if record.is_empty() {
                break;
            }
            ensure!(
                record.get(64..68) == Some(b"  ./"),
                "変更一覧の形式が不正です"
            );
            files.insert(record[68..].to_vec(), record[..64].to_vec());
        }
        while let Some(link) = fields.next() {
            let path = link
                .strip_prefix(b"./")
                .context("リンク名を確認できません")?;
            let target = fields.next().context("リンク先を確認できません")?;
            let mut value = vec![b'@'];
            value.extend_from_slice(target);
            files.insert(path.to_vec(), value);
        }
        Ok(Self { files })
    }

    pub(super) fn rust_digest(&self) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for (path, value) in &self.files {
            if path.ends_with(b".rs") && !generated(path) && !value.starts_with(b"@") {
                digest.update(path);
                digest.update([0]);
                digest.update(value);
            }
        }
        digest.finalize().to_vec()
    }

    pub(super) fn changes(&self, after: &Self) -> Changes {
        let mut result = Changes::default();
        for (path, hash) in &self.files {
            if after.files.get(path) != Some(hash) {
                result.include(path);
            }
        }
        for path in after.files.keys() {
            if !self.files.contains_key(path) {
                result.include(path);
            }
        }
        result
    }
}

fn generated(path: &[u8]) -> bool {
    path.split(|b| *b == b'/').any(|p| {
        matches!(
            p,
            b"CACHEDIR.TAG"
                | b"target"
                | b".cache"
                | b"node_modules"
                | b"__pycache__"
                | b".pytest_cache"
                | b".mypy_cache"
                | b".ruff_cache"
                | b".next"
                | b".turbo"
                | b"coverage"
                | b"dist"
        )
    })
}

impl Changes {
    fn include(&mut self, path: &[u8]) {
        let lower = path.to_ascii_lowercase();
        let mut parts = lower.rsplit(|b| *b == b'/');
        let name = parts.next().unwrap_or_default();
        let ext = name.rsplit(|b| *b == b'.').next().unwrap_or_default();
        if generated(path)
            || matches!(
                ext,
                b"pyc" | b"o" | b"a" | b"so" | b"dylib" | b"dll" | b"exe" | b"class"
            )
        {
            self.generated = true;
        } else if parts
            .clone()
            .any(|c| matches!(c, b"test" | b"tests" | b"__tests__"))
            || name.starts_with(b"test_")
            || name.ends_with(b"_test.rs")
            || name.ends_with(b"_tests.rs")
            || name == b"tests.rs"
        {
            self.tests = true;
        } else if matches!(ext, b"md" | b"rst" | b"txt" | b"mdx" | b"adoc")
            || name == b"readme"
            || parts.any(|p| p == b"docs")
        {
            self.docs = true;
        } else if matches!(
            ext,
            b"rs"
                | b"c"
                | b"h"
                | b"cpp"
                | b"cc"
                | b"py"
                | b"js"
                | b"ts"
                | b"tsx"
                | b"go"
                | b"lua"
                | b"sh"
                | b"rb"
                | b"java"
        ) {
            self.source = true;
        } else {
            self.other = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn classifies_common_paths() {
        let mut changes = Changes::default();
        changes.include(b"target/debug/example.rs");
        changes.include(b"CACHEDIR.TAG");
        assert!(changes.generated && !changes.progress());
        changes.include(b"tests/input.rs");
        changes.include(b"docs/README.md");
        changes.include(b"src/main.rs");
        assert!(changes.tests && changes.docs && changes.source && !changes.other);
    }

    #[test]
    fn progress_ignores_generated_changes() {
        let mut changes = Changes {
            generated: true,
            ..Changes::default()
        };
        assert!(!changes.progress());
        changes.docs = true;
        assert!(changes.progress());
    }

    #[test]
    #[ignore = "Bubblewrap と user namespace が必要"]
    fn snapshots_classify_add_edit_and_generated_files() -> Result<()> {
        let root = tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join("work"))?;
        fs::write(dir.join("work/src.rs"), "fn main() {}")?;
        fs::create_dir_all(dir.join("work/tests"))?;
        fs::write(dir.join("work/tests/check.rs"), "#[test] fn check() {}")?;
        fs::write(dir.join("work/README.md"), "initial")?;
        fs::create_dir_all(dir.join("work/target/debug"))?;
        fs::write(dir.join("work/target/debug/build.bin"), b"one")?;
        std::os::unix::fs::symlink("src.rs", dir.join("work/link"))?;
        fs::write(dir.join("work/line\nbreak.rs"), "example")?;
        let before = Snapshot::read(dir)?;
        assert!(!before.changes(&Snapshot::read(dir)?).progress());
        fs::write(dir.join("work/src.rs"), "fn main() { changed(); }")?;
        fs::write(
            dir.join("work/tests/check.rs"),
            "#[test] fn check_more() {}",
        )?;
        fs::write(dir.join("work/README.md"), "changed")?;
        fs::write(dir.join("work/target/debug/build.bin"), b"two")?;
        fs::write(dir.join("work/target/debug/next.bin"), b"three")?;
        let changes = before.changes(&Snapshot::read(dir)?);
        assert!(changes.source && changes.tests && changes.docs && changes.generated);
        assert!(!changes.other);
        assert!(changes.progress());
        Ok(())
    }
}
