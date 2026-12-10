//! 計画したファイル操作を実行する。Neovim APIは使わない。

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::Path;

use super::plan::Action;

/// 1つの操作を実行する。
pub fn apply(action: &Action) -> io::Result<()> {
    match action {
        Action::Create { path, dir: true } => fs::create_dir_all(path),
        Action::Create { path, dir: false } => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|_| ())
        }
        Action::Delete { path, .. } => remove(path),
        Action::Move { from, to, .. } => {
            refuse_existing(to)?;
            match fs::rename(from, to) {
                // 別のファイルシステムへはrenameできないので、写してから消す。
                Err(err) if err.kind() == ErrorKind::CrossesDevices => {
                    copy(from, to)?;
                    remove(from)
                }
                other => other,
            }
        }
        Action::Copy { from, to, .. } => {
            refuse_existing(to)?;
            copy(from, to)
        }
    }
}

/// 既にあるものを上書きしない（renameは黙って上書きするため）。
fn refuse_existing(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!("既にあります: {}", path.display()),
        ));
    }
    Ok(())
}

/// symlinkはリンク自体を、ディレクトリは中身ごと消す。
fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// symlinkはリンクとして、ディレクトリは中身ごと写す。
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)
    } else if meta.is_dir() {
        fs::create_dir(to)?;
        fs::set_permissions(to, meta.permissions())?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(from, to).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn applies_each_kind_of_action() {
        let root = std::env::temp_dir().join(format!("nvim-config-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/sub/f.txt"), "deep").unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
        let at = |s: &str| -> PathBuf { root.join(s) };

        let steps = [
            Action::Create {
                path: at("new/x.txt"),
                dir: false,
            },
            Action::Create {
                path: at("made/deeper"),
                dir: true,
            },
            Action::Copy {
                from: at("dir"),
                to: at("dir2"),
                dir: true,
            },
            Action::Copy {
                from: at("link"),
                to: at("link2"),
                dir: false,
            },
            Action::Move {
                from: at("a.txt"),
                to: at("b.txt"),
                dir: false,
            },
            Action::Delete {
                path: at("dir"),
                dir: true,
            },
            Action::Delete {
                path: at("link"),
                dir: false,
            },
        ];
        let results: Vec<bool> = steps.iter().map(|a| apply(a).is_ok()).collect();
        let overwrite = apply(&Action::Move {
            from: at("b.txt"),
            to: at("new/x.txt"),
            dir: false,
        });
        let created_twice = apply(&Action::Create {
            path: at("new/x.txt"),
            dir: false,
        });

        let state = (
            at("new/x.txt").is_file(),
            at("made/deeper").is_dir(),
            fs::read_to_string(at("dir2/sub/f.txt")).ok(),
            fs::read_link(at("link2")).ok(),
            fs::read_to_string(at("b.txt")).ok(),
            at("a.txt").exists(),
            at("dir").exists(),
            fs::symlink_metadata(at("link")).is_ok(),
        );
        fs::remove_dir_all(&root).unwrap();

        assert!(results.iter().all(|ok| *ok), "{results:?}");
        assert_eq!(
            state,
            (
                true,
                true,
                Some("deep".to_string()),
                Some(PathBuf::from("a.txt")),
                Some("a".to_string()),
                false,
                false,
                false
            )
        );
        assert_eq!(overwrite.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(created_twice.unwrap_err().kind(), ErrorKind::AlreadyExists);
    }
}
