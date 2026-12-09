//! `gh`を別スレッドで実行し、通知の取得と既読を行う。Neovim APIには触れない。

use std::path::Path;

use super::model::{Notification, Scope};
use crate::harness::github::{Fetched, api_json, first_line, run};

/// 未読の通知を取る。ETagが一致すれば304で回数を消費しない。
pub fn list(
    cwd: &Path,
    scope: Scope,
    etag: Option<&str>,
) -> Result<Fetched<Vec<Notification>>, String> {
    api_json(cwd, &scope.path(), etag, |body| {
        serde_json::from_str(body).map_err(|err| format!("応答を解釈できません: {err}"))
    })
}

/// 通知を既読にする。
pub fn mark_read(cwd: &Path, thread: &str) -> Result<(), String> {
    let path = format!("notifications/threads/{thread}");
    let output = run(cwd, "gh", &["api", "-X", "PATCH", &path, "--silent"])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(first_line(&output.stderr))
    }
}

/// ハーネスを開いたリポジトリの`owner/name`。
pub fn repository(cwd: &Path) -> Option<String> {
    let output = run(
        cwd,
        "gh",
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner",
            "-q",
            ".nameWithOwner",
        ],
    )
    .ok()?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !name.is_empty()).then_some(name)
}
