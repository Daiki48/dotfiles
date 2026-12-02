//! Claude Code・Codex・Antigravityと人間の操作に共通するGit global hookを導入する。

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOOKS: &str = ".config/git/hooks";
/// 各エージェントのhookとGit hookが共有する判定binary。
pub(crate) const GUARD: &str = ".codex/hooks/block-git-write";

/// 削除予定のworktreeを、home配下の設定の参照先にしない。
pub(crate) fn require_main_checkout(dotfiles: &Path) -> Result<()> {
    if dotfiles.join(".git").is_file() {
        bail!("統合後の通常のdotfiles checkoutから実行してください。");
    }
    Ok(())
}

/// dotfilesのfileやdirectoryをhome配下へsymlinkする。既存の別の設定は上書きしない。
pub(crate) fn link(source: &Path, destination: &Path) -> Result<()> {
    if fs::symlink_metadata(source).is_err() {
        bail!("リンク元が見つかりません: {}", source.display());
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() && fs::read_link(destination)? == source {
                return Ok(());
            }
            bail!(
                "既存の設定を保持しました: {}。内容を確認し、退避してから再実行してください。",
                destination.display()
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("既存の設定を確認できません"),
    }
    fs::create_dir_all(destination.parent().context("設定先の親がありません")?)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(source, destination)
        .with_context(|| format!("symlinkを作成できません: {}", destination.display()))?;
    #[cfg(not(unix))]
    bail!("このセットアップはUnix環境に対応しています。");
    #[cfg(unix)]
    Ok(())
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(value),
    }
}

fn global_hooks_path() -> Result<Option<String>> {
    let output = Command::new("git")
        .args(["config", "--global", "--get", "core.hooksPath"])
        .output()
        .context("gitを実行できません")?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        )),
        Some(1) => Ok(None),
        _ => bail!("core.hooksPathを確認できません"),
    }
}

/// `~/.config/git/hooks`をdotfilesへリンクし、`core.hooksPath`が未設定なら設定する。
pub(crate) fn install(dotfiles: &Path, home: &Path) -> Result<()> {
    require_main_checkout(dotfiles)?;
    let destination = home.join(HOOKS);
    link(&dotfiles.join(HOOKS), &destination)?;
    match global_hooks_path()? {
        Some(current) if expand_home(&current, home) == destination => {}
        Some(current) => bail!(
            "既存のcore.hooksPath（{current}）を保持しました。dotfilesのhookを使う場合は内容を確認してから設定を外してください。"
        ),
        None => {
            let status = Command::new("git")
                .args(["config", "--global", "core.hooksPath"])
                .arg(&destination)
                .status()
                .context("gitを実行できません")?;
            if !status.success() {
                bail!("core.hooksPathを設定できません");
            }
        }
    }
    println!("Git global hooks: {}", destination.display());
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn temporary() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "git-hooks-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn link_is_idempotent_and_keeps_other_settings() {
        let root = temporary();
        let source = root.join("dotfiles/hooks");
        fs::create_dir_all(&source).unwrap();
        let destination = root.join("home/.config/git/hooks");
        for _ in 0..2 {
            link(&source, &destination).unwrap();
        }
        assert_eq!(fs::read_link(&destination).unwrap(), source);

        let other = root.join("home/other");
        fs::write(&other, "local").unwrap();
        assert!(link(&source, &other).is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "local");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worktree_checkout_is_refused() {
        let root = temporary();
        fs::write(root.join(".git"), "gitdir: /example/repository").unwrap();
        assert!(require_main_checkout(&root).is_err());
        assert!(install(&root, &root.join("home")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn home_relative_hooks_path_is_expanded() {
        let home = Path::new("/example/home");
        assert_eq!(
            expand_home("~/.config/git/hooks", home),
            home.join(".config/git/hooks")
        );
        assert_eq!(expand_home("/other", home), PathBuf::from("/other"));
    }
}
