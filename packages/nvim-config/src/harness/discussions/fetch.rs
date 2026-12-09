//! `gh`を別スレッドで実行し、Discussionsの一覧と詳細をGraphQLで取得する。Neovim APIには触れない。

use std::path::Path;

use super::model::{
    DETAIL_QUERY, Detail, DetailRepository, LIST_QUERY, ListRepository, Listing, Response,
};
use crate::harness::github::graphql;

fn repository() -> [(&'static str, String); 2] {
    [
        ("owner", "{owner}".to_string()),
        ("name", "{repo}".to_string()),
    ]
}

/// 更新順の一覧。Discussionsが無効なら`Listing::Disabled`。
pub fn list(cwd: &Path) -> Result<Listing, String> {
    let response: Response<ListRepository> = graphql(cwd, LIST_QUERY, &repository())?;
    response
        .data
        .repository
        .map(Listing::from)
        .ok_or_else(|| "リポジトリが見つかりません".to_string())
}

/// Discussionの詳細をGraphQLの1回の呼び出しで取る。
pub fn detail(cwd: &Path, number: u64) -> Result<Detail, String> {
    let mut fields = repository().to_vec();
    fields.push(("number", number.to_string()));
    let response: Response<DetailRepository> = graphql(cwd, DETAIL_QUERY, &fields)?;
    response
        .data
        .repository
        .and_then(|r| r.discussion)
        .ok_or_else(|| format!("Discussion #{number} が見つかりません"))
}
