//! `git`と`df`を別スレッドで実行し、Git欄の材料を集める。Neovim APIには触れない。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::model::{self, LogRequest, Snapshot};

/// 未commit件数を調べるworktreeの上限。多数あっても負荷が増えすぎないようにする。
const WORKTREE_STATUS_LIMIT: usize = 20;

/// エージェントのgit操作と競合しないよう、`index.lock`を取らない設定で実行する。
fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| format!("gitを実行できません: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("gitが失敗しました")
            .to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn disk(path: &Path) -> Option<model::Disk> {
    let output = Command::new("df")
        .args(["-Pk"])
        .arg(path)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    model::parse_df(&String::from_utf8_lossy(&output.stdout))
}

fn worktree_changes(path: &Path) -> Option<usize> {
    if !path.is_dir() {
        return None;
    }
    git(path, &["status", "--porcelain"])
        .ok()
        .map(|out| out.lines().count())
}

/// GitHub側のmainのref。`origin/HEAD`が無ければ`origin/main`、それも無ければ手元の`main`。
fn main_ref(root: &Path) -> String {
    if let Ok(out) = git(root, &["rev-parse", "--abbrev-ref", "origin/HEAD"]) {
        let name = out.trim();
        if !name.is_empty() && name != "origin/HEAD" {
            return name.to_string();
        }
    }
    if git(root, &["rev-parse", "--verify", "--quiet", "origin/main"]).is_ok() {
        return "origin/main".to_string();
    }
    "main".to_string()
}

pub fn snapshot(cwd: &Path, request: LogRequest) -> Result<Snapshot, String> {
    let root = git(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|_| "gitリポジトリではありません".to_string())?;
    let root = PathBuf::from(root.trim());

    let status = model::parse_status(&git(
        &root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
        ],
    )?);

    let unpushed: HashSet<String> = if status.branch.upstream.is_some() {
        git(&root, &["rev-list", "@{upstream}..HEAD"])
            .map(|out| out.lines().map(str::to_string).collect())
            .unwrap_or_default()
    } else {
        HashSet::new()
    };
    let main_ref = main_ref(&root);
    // 1件多く取り、さらに古いcommitがあるかを確かめる。
    let limit = format!("-n{}", request.limit + 1);
    let mut args = vec![
        "log".to_string(),
        limit,
        "--format=%H%x1f%ct%x1f%s%x1f%D".to_string(),
    ];
    args.extend(model::log_range(request.target, &main_ref));
    args.push("--".to_string());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // 空のリポジトリや存在しないmainではlogが失敗するため、空として扱う。
    let log = git(&root, &args)
        .map(|out| model::parse_log(&out, &unpushed))
        .unwrap_or_default();
    let (log, log_more) = model::take_page(log, request.limit);

    let mut worktrees = model::parse_worktrees(&git(&root, &["worktree", "list", "--porcelain"])?);
    for wt in worktrees.iter_mut().take(WORKTREE_STATUS_LIMIT) {
        if !wt.prunable {
            wt.changes = worktree_changes(&wt.path);
        }
    }

    Ok(Snapshot {
        disk: disk(&root),
        root,
        status,
        log_request: request,
        main_ref,
        log,
        log_more,
        worktrees,
    })
}
