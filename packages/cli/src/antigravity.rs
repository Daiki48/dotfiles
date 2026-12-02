use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

const GLOBAL_RULES: &str = ".gemini/GEMINI.md";

fn link_rules(dotfiles: &Path, home: &Path) -> Result<()> {
    // 削除予定のworktreeをグローバル設定の参照先にしない。
    if dotfiles.join(".git").is_file() {
        bail!("統合後の通常のdotfiles checkoutから実行してください。");
    }
    let source = dotfiles.join(GLOBAL_RULES);
    if !source.is_file() {
        bail!("ルールが見つかりません。dotfiles直下で実行してください。");
    }
    let destination = home.join(GLOBAL_RULES);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() && fs::read_link(&destination)? == source {
                return Ok(());
            }
            bail!(
                "既存の設定を保持しました: {}。内容を確認し、退避してから再実行してください。",
                destination.display()
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("既存のグローバルルールを確認できません"),
    }

    #[cfg(unix)]
    {
        fs::create_dir_all(destination.parent().context("設定先の親がありません")?)?;
        std::os::unix::fs::symlink(&source, &destination)
            .context("Antigravityのグローバルルールをリンクできません")?;
    }
    #[cfg(not(unix))]
    bail!("このセットアップはUnix環境に対応しています。");

    Ok(())
}

/// Claude Code・Codexと共有する作業規約。
const SHARED_RULES: &str = ".codex/AGENTS.md";
const GLOBAL_AGENTS_RULES: &str = ".gemini/AGENTS.md";
const HOOKS_FILE: &str = ".gemini/config/hooks.json";
const HOOK_NAME: &str = "dotfiles-agent-guard";

fn hook_entry(home: &Path) -> Value {
    json!({"PreToolUse": [{
        "matcher": "run_command",
        "hooks": [{
            "type": "command",
            "command": format!("{} --agy", home.join(crate::git_hooks::GUARD).display()),
            "timeout": 10,
        }],
    }]})
}

/// global hooks.jsonへ共通のGit/GitHub操作ガードを登録する。他のhookは保持する。
fn install_hooks(home: &Path) -> Result<()> {
    if !home.join(crate::git_hooks::GUARD).is_file() {
        bail!("先にCodexセットアップで共通hookを導入してください。");
    }
    let path = home.join(HOOKS_FILE);
    let mut config = match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!("hooks.jsonが通常fileではありません: {}", path.display())
        }
        Ok(_) => serde_json::from_str::<Value>(&fs::read_to_string(&path)?)
            .with_context(|| format!("hooks.jsonを解析できません: {}", path.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error).context("hooks.jsonを確認できません"),
    };
    let hooks = config
        .as_object_mut()
        .context("hooks.jsonの最上位がobjectではありません")?;
    let entry = hook_entry(home);
    if hooks.get(HOOK_NAME) == Some(&entry) {
        return Ok(());
    }
    hooks.insert(HOOK_NAME.to_string(), entry);
    fs::create_dir_all(path.parent().context("hooks.jsonの親がありません")?)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(
        &temporary,
        format!("{}\n", serde_json::to_string_pretty(&config)?),
    )?;
    fs::rename(&temporary, &path).context("hooks.jsonを更新できません")?;
    Ok(())
}

pub fn setup() -> Result<()> {
    let version = Command::new("agy").arg("--version").output().context(
        "agyを実行できません。公式手順でAntigravity CLIを導入してください: https://antigravity.google/docs/getting-started?tab=cli",
    )?;
    if !version.status.success() {
        bail!("agy --versionが失敗しました。設定は変更していません。");
    }
    let dotfiles = std::env::current_dir().context("現在のディレクトリを取得できません")?;
    let home = home::home_dir().context("homeディレクトリを取得できません")?;
    link_rules(&dotfiles, &home)?;
    crate::git_hooks::link(
        &dotfiles.join(SHARED_RULES),
        &home.join(GLOBAL_AGENTS_RULES),
    )?;
    install_hooks(&home)?;
    crate::git_hooks::install(&dotfiles, &home)?;
    println!(
        "Antigravity CLI {} のグローバルルール・共通規約・hookを設定しました。",
        String::from_utf8_lossy(&version.stdout).trim()
    );
    println!("新しいagyセッションを開始してください。");
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        root: PathBuf,
        dotfiles: PathBuf,
        home: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "antigravity-rules-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let dotfiles = root.join("dotfiles");
            let home = root.join("home");
            fs::create_dir_all(dotfiles.join(".gemini")).unwrap();
            fs::create_dir_all(home.join(".gemini")).unwrap();
            fs::write(dotfiles.join(GLOBAL_RULES), "確認できた事実だけを伝える").unwrap();
            Self {
                root,
                dotfiles,
                home,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn links_only_rules_and_can_be_repeated() {
        let fixture = Fixture::new();
        fs::write(fixture.home.join(".gemini/settings.json"), "local settings").unwrap();
        for _ in 0..2 {
            link_rules(&fixture.dotfiles, &fixture.home).unwrap();
        }
        assert_eq!(
            fs::read_link(fixture.home.join(GLOBAL_RULES)).unwrap(),
            fixture.dotfiles.join(GLOBAL_RULES)
        );
        assert_eq!(
            fs::read_to_string(fixture.home.join(".gemini/settings.json")).unwrap(),
            "local settings"
        );
        assert!(!fixture.home.join(".gemini/policies").exists());
    }

    #[test]
    fn refuses_existing_file_without_overwriting_it() {
        let fixture = Fixture::new();
        let destination = fixture.home.join(GLOBAL_RULES);
        fs::write(&destination, "local rules").unwrap();
        assert!(link_rules(&fixture.dotfiles, &fixture.home).is_err());
        assert_eq!(fs::read_to_string(destination).unwrap(), "local rules");
    }

    #[test]
    fn refuses_other_and_dangling_symlinks() {
        for target in ["other-rules.md", "missing-rules.md"] {
            let fixture = Fixture::new();
            if target == "other-rules.md" {
                fs::write(fixture.home.join(target), "other rules").unwrap();
            }
            let destination = fixture.home.join(GLOBAL_RULES);
            let other = fixture.home.join(target);
            std::os::unix::fs::symlink(&other, &destination).unwrap();
            assert!(link_rules(&fixture.dotfiles, &fixture.home).is_err());
            assert_eq!(fs::read_link(destination).unwrap(), other);
        }
    }

    #[test]
    fn refuses_missing_source_without_creating_a_link() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.dotfiles.join(GLOBAL_RULES)).unwrap();
        assert!(link_rules(&fixture.dotfiles, &fixture.home).is_err());
        assert!(fs::symlink_metadata(fixture.home.join(GLOBAL_RULES)).is_err());
    }

    #[test]
    fn hook_registration_keeps_other_hooks_and_is_idempotent() {
        let fixture = Fixture::new();
        assert!(install_hooks(&fixture.home).is_err());
        let guard = fixture.home.join(crate::git_hooks::GUARD);
        fs::create_dir_all(guard.parent().unwrap()).unwrap();
        fs::write(&guard, "binary").unwrap();

        let path = fixture.home.join(HOOKS_FILE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"local": {"Stop": []}}"#).unwrap();
        for _ in 0..2 {
            install_hooks(&fixture.home).unwrap();
        }
        let config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config["local"], json!({"Stop": []}));
        assert_eq!(config[HOOK_NAME], hook_entry(&fixture.home));
        assert_eq!(config[HOOK_NAME]["PreToolUse"][0]["matcher"], "run_command");

        fs::write(&path, "[]").unwrap();
        assert!(install_hooks(&fixture.home).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]");
    }

    #[test]
    fn refuses_linked_worktree_without_creating_a_link() {
        let fixture = Fixture::new();
        fs::write(fixture.dotfiles.join(".git"), "gitdir: /example/repository").unwrap();
        assert!(link_rules(&fixture.dotfiles, &fixture.home).is_err());
        assert!(fs::symlink_metadata(fixture.home.join(GLOBAL_RULES)).is_err());
    }
}
