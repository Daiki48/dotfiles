#![cfg(target_os = "linux")]
mod changes;
mod dialog;
mod gateway;
mod install;
mod memory;
mod metrics;
mod pty;
mod sandbox;
mod servers;
mod supervise;
mod verify;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Deserialize;
use std::{
    env, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Task {
    #[default]
    Implementation,
    Docs,
    ReadOnly,
}

#[derive(Debug, clap::Args)]
pub struct Options {
    /// プロジェクトの対話を自動保存・復元する
    #[arg(long, conflicts_with_all = ["auto","new_dialog"])]
    dialog: bool,
    /// 前の対話を残して新しい作業場から始める
    #[arg(long, conflicts_with = "auto")]
    new_dialog: bool,
    /// 標準入力の依頼を RPC で実行する
    #[arg(long)]
    auto: bool,
    /// 実装の再開用に定型の進捗だけを保存する
    #[arg(long, requires = "auto", conflicts_with = "resume")]
    save: bool,
    /// 作業場 ID を指定して実装を再開し、記録を更新する
    #[arg(long, requires = "auto", value_parser = memory::id)]
    resume: Option<String>,
    /// 自動実行の検証対象（既定は implementation）
    #[arg(long, requires = "auto")]
    task: Option<Task>,
    /// 本文を含まない計測データを作業場の外に保存する
    #[arg(long, requires = "auto")]
    metrics: bool,
    /// ツールの実行上限（秒、既定 120）
    #[arg(long, requires = "auto", value_parser = clap::value_parser!(u32).range(1..))]
    tool_timeout: Option<u32>,
    /// Cargo のビルドや独立動作検査の上限（秒、既定 600）
    #[arg(long, requires = "auto", value_parser = clap::value_parser!(u32).range(1..))]
    build_timeout: Option<u32>,
    /// 独立環境で追加実行する動作検査用 Bash スクリプト
    #[arg(long, requires = "auto")]
    acceptance: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum Action {
    /// 隔離した名前空間内で削除制限を適用してから Pi に置き換わる
    #[command(hide = true)]
    Enter {
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// 検証した公式版に切り替える
    Install,
    /// 直前の対応版に戻す
    Rollback,
    /// 信頼済みの Git リポジトリの HEAD から専用作業場を作る
    Run(Options),
    /// 現在のプロジェクトの対話記録を空にする
    ForgetDialog,
    /// 作業場を残して再開記録を消去する
    Forget {
        #[arg(value_parser = memory::id)]
        id: String,
    },
    /// 疑似端末で実行ファイルを検査する（隔離は呼び出し側で行う）
    Pty(pty::Options),
    #[command(hide = true)]
    VerifyRequired,
    /// 隔離内の Rust プロジェクトを検証する
    Verify,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Profile {
    model: String,
    port: u16,
    context: u32,
    output: u32,
    reserve: u32,
    recent: u32,
    thinking: String,
    requests: u32,
    seconds: u32,
    #[serde(default)]
    vault_item: Option<String>,
}

impl Profile {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.model.is_empty()
                && self
                    .model
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._/-:".contains(&c))
                && self.port > 0,
            "モデル設定が不正です"
        );
        ensure!(
            self.output > 0
                && self.output <= self.reserve
                && self.reserve < self.context
                && self.recent > 0
                && self.recent < self.context - self.reserve,
            "圧縮・出力予算を確認してください"
        );
        ensure!(
            matches!(self.thinking.as_str(), "off" | "low" | "medium" | "high")
                && self.requests > 0
                && (1..=86400).contains(&self.seconds),
            "思考・実行予算が不正です"
        );
        Ok(())
    }
}

fn unique() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

fn private(path: &Path, dir: bool) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    ensure!(
        (if dir {
            m.is_dir()
        } else {
            m.is_file() && m.nlink() == 1
        }) && m.mode() & 0o077 == 0
            && m.uid() == fs::metadata("/proc/self")?.uid(),
        "所有者と権限を確認してください"
    );
    Ok(())
}

fn write_new(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

fn new_work(root: &Path) -> Result<PathBuf> {
    let home = root.parent().context("HOME が必要です")?;
    let id = unique();
    let session = root.join(&id);
    fs::DirBuilder::new().mode(0o700).create(&session)?;
    let task = session.join("work");
    ensure!(
        Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin")
            .env("HOME", home)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&task)
            .arg("HEAD")
            .status()?
            .success(),
        "専用 worktree の作成に失敗しました"
    );
    eprintln!("作業を ~/.pi-local/{id}/work に保持します");
    Ok(session)
}

pub fn run(action: Action) -> Result<()> {
    if let Action::Pty(options) = action {
        return pty::run(options);
    }
    if let Action::Enter { args } = action {
        return sandbox::enter(args);
    }
    if matches!(action, Action::VerifyRequired) {
        return verify::check_required();
    }
    if matches!(action, Action::Verify) {
        return verify::check();
    }
    ensure!(
        cfg!(target_arch = "x86_64"),
        "この環境用の検証済み Pi はありません"
    );
    let home = PathBuf::from(env::var_os("HOME").context("HOME が必要です")?).canonicalize()?;
    let root = home.join(".pi-local");
    if !root.try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(&root)?
    }
    private(&root, true)?;
    match action {
        Action::Install => install::activate(&root, false),
        Action::Rollback => install::activate(&root, true),
        Action::ForgetDialog => dialog::forget(&root),
        Action::Forget { id } => memory::forget(&root.join(id)),
        Action::Run(mut options) => {
            ensure!(
                !(options.save || options.resume.is_some())
                    || options.task.unwrap_or_default() == Task::Implementation,
                "記録は実装時のみ指定できます"
            );
            if let Some(path) = &mut options.acceptance {
                ensure!(
                    options.task.unwrap_or_default() == Task::Implementation,
                    "動作検査は実装時のみ指定できます"
                );
                *path = path.canonicalize()?;
                ensure!(
                    path.is_file() && path.extension().is_some_and(|s| s == "sh"),
                    "動作検査には .sh ファイルを指定してください"
                );
            }
            if !options.auto
                && let Some(list) = servers::Catalog::load(&root)?
            {
                let binary = install::current(&root)?;
                let mut dialog = if options.dialog || options.new_dialog {
                    dialog::Dialog::open(&root, options.new_dialog)?
                } else {
                    dialog::Dialog::temporary(&root)?
                };
                let dir = dialog.session.clone();
                return list.interact(&mut dialog, &dir, &binary, &options);
            }
            let path = root.join("profile.json");
            private(&path, false)?;
            let profile: Profile = serde_json::from_slice(&fs::read(path)?)
                .map_err(|_| anyhow::anyhow!("非公開設定を確認してください"))?;
            profile.validate()?;
            let binary = install::current(&root)?;
            if let Some(id) = &options.resume {
                return supervise::run(&root.join(id), &binary, profile, options, None);
            }
            if options.dialog || options.new_dialog {
                let mut dialog = dialog::Dialog::open(&root, options.new_dialog)?;
                let dir = dialog.session.clone();
                return supervise::run(&dir, &binary, profile, options, Some(&mut dialog));
            }
            let session = new_work(&root)?;
            supervise::run(&session, &binary, profile, options, None)
        }
        Action::Pty(_) | Action::Verify | Action::VerifyRequired | Action::Enter { .. } => {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generation_omits_private_mapping() -> Result<()> {
        let mut profile: Profile = serde_json::from_str(
            r#"{"model":"example","port":12345,"context":8192,"reserve":2048,"recent":2048,"output":1024,"thinking":"off","requests":5,"seconds":60,"vault_item":"private-placeholder"}"#,
        )?;
        profile.validate()?;
        let tmp = tempfile::tempdir()?;
        sandbox::config(tmp.path(), &profile)?;
        for name in ["settings.json", "models.json"] {
            let data = fs::read_to_string(tmp.path().join(name))?;
            assert!(!data.contains("private-placeholder") && !data.contains("12345"));
        }
        profile.reserve = 8192;
        assert!(profile.validate().is_err());
        profile.reserve = 2048;
        profile.output = 4096;
        assert!(profile.validate().is_err());
        Ok(())
    }
    #[test]
    fn rejects_links_and_shared_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("profile.json");
        write_new(&path, b"{}", 0o600)?;
        private(&path, false)?;
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(private(&link, false).is_err());
        fs::hard_link(&path, tmp.path().join("other"))?;
        assert!(private(&path, false).is_err());
        Ok(())
    }
}
