//! `gh`でGitHub APIを呼ぶ共通処理。別スレッドから呼び、Neovim APIには触れない。
//! 一覧はETag付きで取得し、変化がなければ304で回数を消費しない。

use std::path::Path;
use std::process::Command;

use serde::de::DeserializeOwned;

use super::ci::model::parse_http;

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

pub fn run(cwd: &Path, program: &str, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| format!("{program}を実行できません: {err}"))
}

pub fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("不明なエラー")
        .to_string()
}

/// `gh api -i`をETag付きで呼ぶ。304なら`NotModified`を返す。
pub fn api_json<T, F>(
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

/// GraphQLのqueryを1回呼ぶ。`{owner}`・`{repo}`は`gh`がcwdのリポジトリで置き換える。
/// `fields`は`-F`で渡す変数。GraphQLのエラーは`gh`が失敗として返す。
pub fn graphql<T: DeserializeOwned>(
    cwd: &Path,
    query: &str,
    fields: &[(&str, String)],
) -> Result<T, String> {
    let query = format!("query={query}");
    let fields: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut args = vec!["api", "graphql", "-f", &query];
    for field in &fields {
        args.extend(["-F", field]);
    }
    let output = run(cwd, "gh", &args)?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).map_err(|err| format!("応答を解釈できません: {err}"))
}

/// `gh`を実行する。`input`があればstdinで渡す（本文をコマンドラインやログに出さない）。
/// 失敗したら、stderrの最初の行を返す。
pub fn gh(cwd: &Path, args: &[String], input: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("gh")
        .args(args)
        .current_dir(cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("ghを実行できません: {err}"))?;
    if let Some(input) = input {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ghへ本文を渡せません".to_string())?;
        stdin
            .write_all(input.as_bytes())
            .map_err(|err| format!("ghへ本文を渡せません: {err}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("ghの終了を待てません: {err}"))?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// PRまたはIssueにコメントを投稿し、投稿したコメントのURLを返す（PRもIssueと同じAPI）。
/// 本文はJSONにしてstdinで渡し、コマンドラインやログに出さない。
pub fn post_comment(cwd: &Path, number: u64, body: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;

    let path = format!("repos/{{owner}}/{{repo}}/issues/{number}/comments");
    let mut child = Command::new("gh")
        .args(["api", "-X", "POST", &path, "--input", "-"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("ghを実行できません: {err}"))?;
    let payload = serde_json::json!({ "body": body }).to_string();
    child
        .stdin
        .take()
        .ok_or_else(|| "ghへ本文を渡せません".to_string())?
        .write_all(payload.as_bytes())
        .map_err(|err| format!("ghへ本文を渡せません: {err}"))?;
    let output = child
        .wait_with_output()
        .map_err(|err| format!("ghの終了を待てません: {err}"))?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    let created: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("応答を解釈できません: {err}"))?;
    Ok(created
        .get("html_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string())
}
