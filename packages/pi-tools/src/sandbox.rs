use super::*;
use landlock::{
    AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus,
};
use serde_json::json;
use std::os::unix::process::CommandExt;

// 作業中の通常の上書きは許可するが、既存エントリの削除や移動は子孫も含め拒否する。
fn protect(temporary: &[&Path]) -> Result<()> {
    let rights = AccessFs::RemoveDir | AccessFs::RemoveFile | AccessFs::Refer;
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(rights)?
        .create()?;
    for path in temporary {
        rules = rules.add_rule(PathBeneath::new(PathFd::new(path)?, rights))?;
    }
    ensure!(
        rules.restrict_self()?.ruleset == RulesetStatus::FullyEnforced,
        "削除制限を適用できません"
    );
    Ok(())
}

pub(super) fn enter(args: Vec<String>) -> Result<()> {
    protect(&[
        Path::new("/tmp"),
        Path::new("/home/pi"),
        Path::new("/agent"),
    ])?;
    Err(Command::new("/opt/pi").args(args).exec().into())
}

pub(super) fn base() -> Result<Command> {
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/home/pi",
        "--setenv",
        "HOME",
        "/home/pi",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--setenv",
        "PATH",
        "/rust/bin:/usr/bin:/bin",
        "--symlink",
        "usr/bin",
        "/bin",
    ]);
    for lib in ["lib", "lib64", "libexec"] {
        let path = format!("/usr/{lib}");
        if Path::new(&path).exists() {
            cmd.args([
                "--ro-bind",
                &path,
                &path,
                "--symlink",
                &format!("usr/{lib}"),
                &format!("/{lib}"),
            ]);
        }
    }
    Ok(cmd)
}

pub(super) fn project(dir: &Path) -> Result<Command> {
    let output = Command::new("rustup")
        .args(["which", "--toolchain", "stable", "rustc"])
        .current_dir("/")
        .env_remove("BW_SESSION")
        .output()?;
    ensure!(output.status.success(), "rustup stable が必要です");
    let rust = Path::new(std::str::from_utf8(&output.stdout)?.trim())
        .ancestors()
        .nth(2)
        .context("不明な toolchain")?;
    let mut cmd = base()?;
    let tools = "sh bash cat head tail rg fd find grep sort sed awk tr cut wc ls pwd sha256sum mkdir cp mv touch printf diff basename dirname gcc cc as ld ar make socat timeout python3";
    for file in tools.split_whitespace() {
        let path = format!("/usr/bin/{file}");
        if Path::new(&path).exists() {
            cmd.args(["--ro-bind", &path, &path]);
        }
    }
    cmd.args(["--ro-bind", "/usr/include", "/usr/include", "--ro-bind"])
        .arg(rust)
        .arg("/rust")
        .arg("--ro-bind")
        .arg(env::current_exe()?)
        .arg("/usr/bin/cli")
        .args([
            "--setenv",
            "PYTHONDONTWRITEBYTECODE",
            "1",
            "--setenv",
            "CARGO_NET_OFFLINE",
            "true",
            "--setenv",
            "CARGO_TARGET_DIR",
            "/tmp/target",
            "--setenv",
            "CARGO_HOME",
            "/tmp/cargo",
            "--bind",
        ])
        .arg(dir.join("work"))
        .args([
            "/work",
            "--ro-bind",
            "/dev/null",
            "/work/.git",
            "--chdir",
            "/work",
        ]);
    Ok(cmd)
}

pub(super) fn config(dir: &Path, p: &Profile) -> Result<()> {
    let settings = json!({"defaultProjectTrust":"never","compaction":{"enabled":true,"reserveTokens":p.reserve,"keepRecentTokens":p.recent},"retry":{"enabled":false}});
    let models = json!({"providers":{"local":{"baseUrl":"http://127.0.0.1:8080/v1","api":"openai-completions","apiKey":"local","models":[{
        "id":p.model,"name":p.model,"contextWindow":p.context,"maxTokens":p.output,"reasoning":p.thinking!="off","input":["text"]
    }]}}});
    for (file, value) in [("settings.json", settings), ("models.json", models)] {
        write_new(&dir.join(file), &serde_json::to_vec(&value)?, 0o600)?;
    }
    Ok(())
}

fn instructions(task: Task, auto: bool) -> String {
    let mut instructions = String::from(
        "プロジェクトの規約と依頼範囲を守る。差分編集を優先し、必要な箇所だけ読む。破壊操作・認証・公開は行わない。未検証や失敗は明記する。",
    );
    if task == Task::Implementation {
        instructions.push_str("Rust は cli pi verify で検査し、失敗時は原因を修正する。");
        if auto {
            instructions.push_str("まず最小の動く部分を短い編集で保存する。一度に全体を書かず、機能ごとに小さく編集し、依頼の動作を確かめるテストを実行する。");
        }
    } else if task == Task::ReadOnly {
        instructions.push_str("読み取りと報告のみ。ファイルを変更しない。");
    } else {
        instructions.push_str("文書のみを編集し、実装やテストには手を加えない。");
    }
    if !auto && task == Task::Implementation {
        instructions.push_str(concat!(
            "中断後は最新の依頼を読み、訂正後の仕様と現在のファイルから実装済み・残件を区別する。",
            "確認だけなら停止を維持し編集しない。残件の実装を明示されたら、その範囲に限り前の停止は終了。実装済みの部分は書き直さない。",
            "CLI の接続だけが残っていれば既存の関数を呼び、指定のオプションだけを追加する。指定のない位置引数は加えず、他の動作は変えない。",
            "表示を切り替えるオプションでは通常出力を混ぜず、複数行の入力で標準出力全体を期待値と照合する。",
            "既存テストの成功だけで完了とせず、残件の実装と検査を確かめてから報告する。",
        ));
    }
    if !auto {
        instructions.push_str(concat!(
            "この作業場に Git はない。git status や git diff を含む Git 操作は試さず、対象ファイルを直接読んで確認する。",
            "検査報告は実際に確認した成否と件数を簡潔に示す。出力を引用するときは元の結果と一字ずつ照合する。",
            "レビューでは指定された対象に絞り、指摘ごとに仕様の根拠、期待値、実装の挙動を照合する。",
            "静的レビューでは最小の反例を選び、仕様とコードを別々に手で追って出力を確かめる。未確認の行番号は書かない。",
            "関数の戻り値と呼び出し元の変数を区別し、出力元を確かめる。",
            "文字列の反例では入力・期待値・実際の出力を同じ表記で示し、エスケープ表記と実際の文字を区別する。",
            "静的レビューだけを頼まれたら、完了判定の対象はレビュー作業。対象コードの合否とは別に報告する。",
            "依頼された調査と報告をすべて済ませたら「レビュー完了」と明記する。不具合の発見や指示どおりの未実行は未完了の理由にならない。",
            "調査が不足すれば未完了とし、検査を実行していなければその旨も明記する。",
            "CLI のレビューは最初に仕様を「オプション」「関数」「その他の明示された呼び出し方」に分類してから判定する。",
            "例として size 関数がある場合、「--size と size」は --size がオプション、size が関数。名前の併記だけでは位置引数の仕様にならない。",
            "別の呼び出し方が明記された場合はそれも検証する。別名の欠如を指摘する場合は、その呼び方を要求する記述を示す。",
            "関数名だけが根拠など、曖昧な要件は不具合に数えず、必要なら確認事項とする。",
        ));
    }
    instructions
}

pub(super) fn pi(
    dir: &Path,
    runtime: &Path,
    binary: &Path,
    p: &Profile,
    options: &Options,
    dialog: Option<&Path>,
) -> Result<Command> {
    ensure!(Path::new("/usr/bin/socat").is_file(), "socat が必要です");
    let mut cmd = project(dir)?;
    cmd.arg("--ro-bind")
        .arg(binary.with_added_extension("json"))
        .args(["/opt/package.json", "--ro-bind"])
        .arg(binary)
        .arg("/opt/pi")
        .arg("--ro-bind")
        .arg(runtime.join("api"))
        .arg("/api");
    for file in ["models.json", "settings.json"] {
        cmd.arg("--ro-bind")
            .arg(runtime.join(file))
            .arg(format!("/agent/{file}"));
    }
    let task = options.task.unwrap_or_default();
    let instructions = instructions(task, options.auto);
    if task == Task::ReadOnly {
        cmd.args(["--remount-ro", "/work"]);
    }
    let tools = if task == Task::ReadOnly {
        "read,bash"
    } else {
        "read,bash,edit,write"
    };
    cmd.args(["--setenv", "PI_OFFLINE", "1"]);
    if let Some(path) = dialog {
        if runtime.join("managed").is_file() {
            cmd.args([
                "--setenv",
                "PI_LOCAL_MENU",
                if options.dialog || options.new_dialog {
                    "saved"
                } else {
                    "private"
                },
            ]);
        }
        // ホストが一時ファイルの名前を外すまで、Pi に会話を書かせない。
        cmd.arg("--ro-bind")
            .arg(runtime.join("resume.ts"))
            .arg("/resume.ts")
            .arg("--bind")
            .arg(path)
            .args([
                "/dialog.jsonl",
                "--ro-bind",
                "/usr/bin/sleep",
                "/usr/bin/sleep",
                "/bin/sh",
                "-ec",
                r#"printf . > /dialog.jsonl
until [ "$(find /dialog.jsonl -links 0 -print)" = /dialog.jsonl ]; do sleep 0.05; done
until grep -qx ' ' /dialog.jsonl; do sleep 0.05; done
exec "$@""#,
                "init",
            ]);
    }
    cmd.args(["/bin/sh","-ec",
        "socat TCP4-LISTEN:8080,bind=127.0.0.1,reuseaddr,fork UNIX-CONNECT:/api >/dev/null 2>&1 & exec /usr/bin/cli pi enter -- \"$@\"",
        "pi","--agent-dir","/agent","--offline","--no-approve","--no-extensions","--no-mcp","--no-skills",
        "--no-prompt-templates","--no-themes","--tools",tools,"--model"])
        .arg(format!("local/{}",p.model)).args(["--thinking",&p.thinking,"--append-system-prompt",&instructions]);
    if dialog.is_some() {
        cmd.args(["--session", "/dialog.jsonl", "--extension", "/resume.ts"]);
    } else {
        cmd.arg("--no-session");
    }
    if options.auto {
        cmd.args(["--mode", "rpc"]);
    } else {
        // 入力欄を会話の直後に置き、スクロール履歴は端末に任せる。
        cmd.args(["--tui-mode", "regular"]);
    }
    Ok(cmd)
}

#[cfg(test)]
#[test]
fn dialog_guidance_is_separate_from_automatic_tasks() {
    let dialog = instructions(Task::Implementation, false);
    assert!(dialog.contains("確認だけなら停止を維持"));
    assert!(dialog.contains("その範囲に限り前の停止は終了"));
    assert!(dialog.contains("標準出力全体"));
    for task in [Task::Docs, Task::ReadOnly] {
        assert!(!instructions(task, false).contains("前の停止は終了"));
    }
    assert!(dialog.contains("Git 操作は試さず"));
    assert!(dialog.contains("元の結果と一字ずつ照合"));
    assert!(dialog.contains("指摘ごとに仕様の根拠"));
    assert!(dialog.contains("その呼び方を要求する記述を示す"));
    assert!(dialog.contains("名前の併記だけでは位置引数"));
    assert!(dialog.contains("別の呼び出し方が明記"));
    assert!(dialog.contains("不具合に数えず"));
    assert!(dialog.contains("仕様とコードを別々に手で追って"));
    assert!(dialog.contains("関数の戻り値と呼び出し元の変数を区別"));
    assert!(dialog.contains("エスケープ表記と実際の文字を区別"));
    assert!(dialog.contains("レビュー作業"));
    assert!(dialog.contains("調査が不足すれば未完了"));
    for task in [Task::Implementation, Task::Docs, Task::ReadOnly] {
        let auto = instructions(task, true);
        assert!(!auto.contains("前の停止は終了"));
        assert!(!auto.contains("Git 操作は試さず"));
        assert!(!auto.contains("指摘ごとに仕様の根拠"));
        assert!(!auto.contains("静的レビュー"));
    }
    assert!(instructions(Task::Implementation, true).contains("テストを実行する"));
}

#[cfg(test)]
#[test]
#[ignore = "Linux の user namespace、bubblewrap と stable toolchain が必要"]
fn isolated_project() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join("work"))?;
    write_new(&dir.join("work/.git"), b"outside", 0o600)?;
    write_new(&dir.join("outside"), b"synthetic", 0o600)?;
    std::os::unix::fs::symlink(dir.join("outside"), dir.join("work/link"))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let socket = std::os::unix::net::UnixListener::bind(dir.join("sock"))?;
    let output=project(dir)?.args(["/bin/bash","-ec",r#"
        test -z "${BW_SESSION:-}${SSH_AUTH_SOCK:-}"
        test ! -e "$1" && test ! -e link
        if cat .git || cat link || printf x >link; then exit 1; fi
        if socat -u /dev/null "TCP4:127.0.0.1:$2" || socat -u /dev/null "UNIX-CONNECT:$3"; then exit 1; fi
        for name in node bun npm deno bw gh; do if command -v "$name"; then exit 1; fi; done
        printf allowed > result
    "#,"test"]).arg(dir.join("outside")).arg(listener.local_addr()?.port().to_string()).arg(socket.local_addr()?.as_pathname().unwrap()).output()?;
    assert!(output.status.success());
    assert_eq!(fs::read(dir.join("outside"))?, b"synthetic");
    assert_eq!(fs::read(dir.join("work/result"))?, b"allowed");
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "Linux の user namespace、bubblewrap、stable toolchain とシステム Python 3 が必要"]
fn isolated_python_unittest() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let work = dir.join("work");
    fs::create_dir(&work)?;
    write_new(&work.join(".git"), b"outside", 0o600)?;
    write_new(
        &work.join("test_limit.py"),
        br#"import unittest
from limit import cap

class TestLimit(unittest.TestCase):
    def test_upper(self):
        self.assertEqual(cap(19), 12)
"#,
        0o600,
    )?;
    for (method, success) in [("max", false), ("min", true)] {
        fs::write(
            work.join("limit.py"),
            format!("def cap(value): return {method}(value, 12)\n"),
        )?;
        let result = project(dir)?.args(["python3", "-m", "unittest"]).output()?;
        let report = String::from_utf8(result.stderr)?;
        assert!(report.contains("Ran 1 test"), "{report}");
        assert_eq!(result.status.success(), success, "{report}");
        assert!(report.contains(if success { "OK" } else { "AssertionError" }));
        assert!(!work.join("__pycache__").exists());
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "Landlock ABI 2 以上が必要"]
fn preserves_unverified_edits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let work = root.path().join("work");
    let scratch = root.path().join("scratch");
    fs::create_dir(&work)?;
    fs::create_dir(&scratch)?;
    let original = work.join("source");
    fs::write(&original, "initial")?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                protect(&[&scratch])?;
                fs::write(&original, "edited")?;
                fs::write(work.join("new"), "added")?;
                ensure!(fs::rename(&original, work.join("hidden")).is_err());
                let result = Command::new("/usr/bin/find")
                    .arg(&work)
                    .arg("-delete")
                    .output()?;
                ensure!(!result.status.success());
                ensure!(
                    fs::read_to_string(&original)? == "edited"
                        && fs::read_to_string(work.join("new"))? == "added"
                );
                fs::write(scratch.join("a"), "temporary")?;
                fs::rename(scratch.join("a"), scratch.join("b"))?;
                Ok(())
            })
            .join()
            .unwrap()
    })
}
