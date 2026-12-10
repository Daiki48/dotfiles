//! `gh`を別スレッドで実行し、PRの一覧と詳細を取得する。Neovim APIには触れない。

use std::path::Path;

use super::model::{
    DETAIL_QUERY, Detail, DetailResponse, DiffSource, FilePair, LIST_LIMIT, Pull, content_lines,
    parse_name_status,
};
use crate::harness::github::{Fetched, api_json, first_line, graphql, run};

/// openのPRを更新順に取る。ETagが一致すれば304で回数を消費しない。
pub fn list(cwd: &Path, etag: Option<&str>) -> Result<Fetched<Vec<Pull>>, String> {
    let path = format!(
        "repos/{{owner}}/{{repo}}/pulls?state=open&sort=updated&direction=desc&per_page={LIST_LIMIT}"
    );
    api_json(cwd, &path, etag, |body| {
        serde_json::from_str(body).map_err(|err| format!("応答を解釈できません: {err}"))
    })
}

/// PRの詳細をGraphQLの1回の呼び出しで取る。
pub fn detail(cwd: &Path, number: u64) -> Result<Detail, String> {
    let response: DetailResponse = graphql(
        cwd,
        DETAIL_QUERY,
        &[
            ("owner", "{owner}".to_string()),
            ("name", "{repo}".to_string()),
            ("number", number.to_string()),
        ],
    )?;
    response
        .data
        .repository
        .and_then(|r| r.pull_request)
        .ok_or_else(|| format!("PR #{number} が見つかりません"))
}

/// 読み取りの`git`。エージェントのgit操作と競合しないよう`index.lock`を取らない。
fn git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut all = vec!["--no-optional-locks"];
    all.extend_from_slice(args);
    let output = run(cwd, "git", &all)?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    Ok(output.stdout)
}

fn has_commit(cwd: &Path, oid: &str) -> bool {
    git(cwd, &["cat-file", "-e", &format!("{oid}^{{commit}}")]).is_ok()
}

/// PRのheadとbaseのcommitを手元に揃える。足りなければ`origin`からobjectだけを取得し、
/// branch・remote-tracking ref・`FETCH_HEAD`は書き換えない。
fn ensure_commits(cwd: &Path, source: &DiffSource) -> Result<(), String> {
    if source.base_oid.is_empty() || source.head_oid.is_empty() {
        return Err("PRのcommitが分かりません（r で更新してから開き直してください）".to_string());
    }
    let oids = [source.base_oid.as_str(), source.head_oid.as_str()];
    if oids.iter().all(|oid| has_commit(cwd, oid)) {
        return Ok(());
    }
    let head = format!("refs/pull/{}/head", source.number);
    let base = format!("refs/heads/{}", source.base_ref);
    // 別スレッドで認証の入力を待ち続けないよう、入力を求めずに失敗させる。
    let output = std::process::Command::new("git")
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "--no-auto-maintenance",
            "origin",
            &head,
            &base,
        ])
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| format!("gitを実行できません: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "PRのcommitを取得できません: {}",
            first_line(&output.stderr)
        ));
    }
    if oids.iter().all(|oid| has_commit(cwd, oid)) {
        Ok(())
    } else {
        Err("PRが更新された可能性があります（r で更新してから開き直してください）".to_string())
    }
}

/// GitHubと同じく、baseとheadの分岐点からの差分にする。
fn merge_base(cwd: &Path, source: &DiffSource) -> Result<String, String> {
    ensure_commits(cwd, source)?;
    let out = git(cwd, &["merge-base", &source.base_oid, &source.head_oid])?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// PR全体の統計とpatch。
pub fn patch(cwd: &Path, source: &DiffSource) -> Result<Vec<String>, String> {
    let base = merge_base(cwd, source)?;
    let out = git(
        cwd,
        &[
            "diff",
            "--stat",
            "--patch",
            "--find-renames",
            "--no-color",
            "--no-ext-diff",
            &base,
            &source.head_oid,
        ],
    )?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .map(str::to_string)
        .collect())
}

/// 1ファイルの変更前と変更後。renameは元のpathの内容と比べる。
pub fn file_pair(cwd: &Path, source: &DiffSource, path: &str) -> Result<FilePair, String> {
    let base = merge_base(cwd, source)?;
    let out = git(
        cwd,
        &[
            "diff",
            "--name-status",
            "--find-renames",
            "-z",
            &base,
            &source.head_oid,
        ],
    )?;
    let entry = parse_name_status(&String::from_utf8_lossy(&out))
        .into_iter()
        .find(|e| e.path == path)
        .ok_or_else(|| format!("{path} の変更が見つかりません"))?;
    let old_path = entry.old.clone().unwrap_or_else(|| path.to_string());
    let show = |rev: &str, file: &str| {
        git(cwd, &["show", &format!("{rev}:{file}")]).map(|bytes| content_lines(&bytes))
    };
    let before = match entry.status {
        'A' => None,
        _ => Some(show(&base, &old_path)?),
    };
    let after = match entry.status {
        'D' => None,
        _ => Some(show(&source.head_oid, path)?),
    };
    Ok(FilePair {
        path: path.to_string(),
        old_path,
        before,
        after,
        head_oid: source.head_oid.clone(),
    })
}
