//! `gh`を別スレッドで実行し、PRの一覧と詳細を取得する。Neovim APIには触れない。

use std::path::Path;

use super::model::{DETAIL_QUERY, Detail, DetailResponse, LIST_LIMIT, Pull};
use crate::harness::github::{Fetched, api_json, graphql};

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
