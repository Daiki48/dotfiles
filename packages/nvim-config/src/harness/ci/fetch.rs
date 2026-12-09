//! `gh`と`git`を別スレッドで実行し、結果を返す。Neovim APIには触れない。

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use super::model::{Job, JobsResponse, Run, RunsResponse, Target, mark_tags, parse_http};

/// branchを絞ったときに1回で取得するrunの件数。
const RUN_LIMIT: usize = 5;
/// 全branchのときに1回で取得するrunの件数。複数のbranchが混ざるため多めにする。
const RUN_LIMIT_ALL: usize = 10;

/// 1回で取得するrunの件数。これより少なければ、それ以上古いrunは無い。
pub fn page_size(branch: Option<&str>) -> usize {
    if branch.is_some() {
        RUN_LIMIT
    } else {
        RUN_LIMIT_ALL
    }
}

/// ETag付きの取得結果。
#[derive(Debug)]
pub enum Fetched<T> {
    /// 304。前回の値をそのまま使う。
    NotModified,
    Body {
        etag: Option<String>,
        value: T,
    },
}

/// メインスレッドへ返す結果。
#[derive(Debug)]
pub enum Response {
    Runs {
        /// 取得を始めたときの対象。
        target: Target,
        /// 絞り込んだbranch。全branchなら`None`。
        branch: Result<Option<String>, String>,
        result: Result<Fetched<Vec<Run>>, String>,
    },
    Jobs {
        run: u64,
        result: Result<Fetched<Vec<Job>>, String>,
    },
    Log {
        job: u64,
        result: Result<String, String>,
    },
    /// 「さらに読み込む」で取得した古いrun。
    More {
        /// 取得を始めたときの対象。
        target: Target,
        page: usize,
        result: Result<(usize, Vec<Run>), String>,
    },
    Rate(Option<(u64, u64)>),
}

fn run(cwd: &Path, program: &str, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| format!("{program}を実行できません: {err}"))
}

fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("不明なエラー")
        .to_string()
}

/// 今のbranch名。detached HEADでは`HEAD`になる。
pub fn current_branch(cwd: &Path) -> Result<String, String> {
    let output = run(cwd, "git", &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if !output.status.success() {
        return Err("gitリポジトリではありません".to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `gh api -i`をETag付きで呼ぶ。304なら`NotModified`を返す。
fn api_json<T, F>(
    cwd: &Path,
    path: &str,
    etag: Option<&str>,
    parse: F,
) -> Result<Fetched<T>, String>
where
    F: FnOnce(&str) -> Result<T, String>,
{
    let header = etag.map(|e| format!("If-None-Match: {e}"));
    let mut args = vec!["api", "-i"];
    if let Some(header) = header.as_deref() {
        args.extend(["-H", header]);
    }
    args.push(path);
    let output = run(cwd, "gh", &args)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_http(&stdout) {
        Some((304, _, _)) => Ok(Fetched::NotModified),
        Some((200..=299, etag, body)) => Ok(Fetched::Body {
            etag,
            value: parse(body)?,
        }),
        Some((status, _, _)) => Err(format!("HTTP {status}: {}", first_line(&output.stderr))),
        None => Err(first_line(&output.stderr)),
    }
}

/// branchの文字をURLのquery用に符号化する。
fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// runの一覧を取るAPIのpath。`branch`が`None`ならbranchを絞らない。`page`は1始まり。
fn runs_path(branch: Option<&str>, page: usize) -> String {
    let size = page_size(branch);
    let mut path = match branch {
        Some(branch) => format!(
            "repos/{{owner}}/{{repo}}/actions/runs?branch={}&per_page={size}",
            encode_query(branch)
        ),
        None => format!("repos/{{owner}}/{{repo}}/actions/runs?per_page={size}"),
    };
    if page > 1 {
        path.push_str(&format!("&page={page}"));
    }
    path
}

/// 手元のタグ名。取得できなければ空とし、タグのpushを`push`のまま表示する。
fn local_tags(cwd: &Path) -> HashSet<String> {
    run(cwd, "git", &["--no-optional-locks", "tag", "--list"])
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn runs(
    cwd: &Path,
    branch: Option<&str>,
    page: usize,
    etag: Option<&str>,
) -> Result<Fetched<Vec<Run>>, String> {
    let path = runs_path(branch, page);
    api_json(cwd, &path, etag, |body| {
        let mut runs = serde_json::from_str::<RunsResponse>(body)
            .map(|r| r.workflow_runs)
            .map_err(|err| format!("応答を解釈できません: {err}"))?;
        mark_tags(&mut runs, &local_tags(cwd));
        Ok(runs)
    })
}

pub fn jobs(cwd: &Path, run: u64, etag: Option<&str>) -> Result<Fetched<Vec<Job>>, String> {
    let path = format!("repos/{{owner}}/{{repo}}/actions/runs/{run}/jobs?per_page=100");
    api_json(cwd, &path, etag, |body| {
        serde_json::from_str::<JobsResponse>(body)
            .map(|r| r.jobs)
            .map_err(|err| format!("応答を解釈できません: {err}"))
    })
}

/// jobの生ログ。ログにはエスケープシーケンスが含まれるため、`gh`の表示拒否を解除して受け取る。
pub fn log(cwd: &Path, job: u64) -> Result<String, String> {
    let path = format!("repos/{{owner}}/{{repo}}/actions/jobs/{job}/logs");
    let output = run(cwd, "gh", &["api", "--allow-escape-sequences", &path])?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 残りのAPI回数。`rate_limit`は回数を消費しない。
pub fn rate(cwd: &Path) -> Option<(u64, u64)> {
    let output = run(
        cwd,
        "gh",
        &[
            "api",
            "rate_limit",
            "--jq",
            r#".resources.core | "\(.remaining) \(.limit)""#,
        ],
    )
    .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (remaining, limit) = text.trim().split_once(' ')?;
    Some((remaining.parse().ok()?, limit.parse().ok()?))
}

/// 絞り込むbranch。全branchなら`None`。gitリポジトリでなければ対象によらず失敗する。
pub fn resolve_branch(cwd: &Path, target: Target) -> Result<Option<String>, String> {
    let current = current_branch(cwd)?;
    Ok(match target {
        Target::All => None,
        Target::Current => Some(current),
        Target::Main => Some("main".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_query_keeps_branch_slashes_and_escapes_specials() {
        assert_eq!(encode_query("feat/x-1_a.b"), "feat/x-1_a.b");
        assert_eq!(encode_query("a&b#c"), "a%26b%23c");
    }

    #[test]
    fn runs_path_filters_by_branch_only_when_given() {
        assert_eq!(
            runs_path(Some("feat/a&b"), 1),
            "repos/{owner}/{repo}/actions/runs?branch=feat/a%26b&per_page=5"
        );
        assert_eq!(
            runs_path(None, 1),
            "repos/{owner}/{repo}/actions/runs?per_page=10"
        );
    }

    #[test]
    fn runs_path_adds_page_only_after_first() {
        assert_eq!(
            runs_path(None, 3),
            "repos/{owner}/{repo}/actions/runs?per_page=10&page=3"
        );
        assert_eq!(
            runs_path(Some("main"), 2),
            "repos/{owner}/{repo}/actions/runs?branch=main&per_page=5&page=2"
        );
    }
}
