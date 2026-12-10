//! 今のリポジトリのIssue・PR・Discussionを`gh`で検索するpicker。Neovim APIには触れない。
//! 入力はGitHubの検索構文（`label:bug is:closed 認証`など）をそのまま使う。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use super::grep::Found;
use super::item::{Action, Item};
use super::sources::LiveSearch;
use crate::harness::{GithubItem, ago, now, sanitize};

/// 入力が止まってから検索するまでの時間。打つたびにAPIを呼ばないため。
const DEBOUNCE: Duration = Duration::from_millis(300);
/// 1回の検索で取る件数。
const LIMIT: u32 = 50;

const SEARCH_QUERY: &str = "query($q: String!, $type: SearchType!, $first: Int!) {
  search(query: $q, type: $type, first: $first) {
    issueCount
    discussionCount
    nodes {
      __typename
      ... on Issue { number title state updatedAt author { login } labels(first: 5) { nodes { name } } }
      ... on PullRequest { number title state isDraft updatedAt author { login } labels(first: 5) { nodes { name } } }
      ... on Discussion { number title closed isAnswered updatedAt author { login } category { name } }
    }
  }
}";

/// 検索する種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Issues,
    Prs,
    Discussions,
}

impl Topic {
    pub fn title(self) -> &'static str {
        match self {
            Topic::Issues => "GitHub Issues",
            Topic::Prs => "GitHub Pull Requests",
            Topic::Discussions => "GitHub Discussions",
        }
    }

    fn search_type(self) -> &'static str {
        match self {
            Topic::Issues | Topic::Prs => "ISSUE",
            Topic::Discussions => "DISCUSSION",
        }
    }
}

/// 入力のたびに検索するpicker。リポジトリ名は最初の検索で1回だけ調べる。
pub fn live(topic: Topic, cwd: PathBuf) -> LiveSearch {
    let repo: Arc<Mutex<Option<String>>> = Arc::default();
    Arc::new(move |input: &str, cancelled: &dyn Fn() -> bool| {
        std::thread::sleep(DEBOUNCE);
        if cancelled() {
            return None;
        }
        let found = resolve_repo(&cwd, &repo).and_then(|repo| {
            if cancelled() {
                return Ok(None);
            }
            search(&cwd, topic, &repo, input).map(Some)
        });
        match found {
            Ok(found) => found,
            Err(error) => Some(Found {
                error: Some(error),
                ..Found::default()
            }),
        }
    })
}

/// `owner/name`。`gh`の既定のリポジトリ（`gh repo set-default`）に従う。
fn resolve_repo(cwd: &Path, cache: &Mutex<Option<String>>) -> Result<String, String> {
    let mut cache = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(repo) = cache.as_ref() {
        return Ok(repo.clone());
    }
    let output = gh(
        cwd,
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner",
            "--jq",
            ".nameWithOwner",
        ],
    )?;
    let repo = String::from_utf8_lossy(&output).trim().to_string();
    if repo.is_empty() {
        return Err("リポジトリを特定できません".to_string());
    }
    *cache = Some(repo.clone());
    Ok(repo)
}

fn search(cwd: &Path, topic: Topic, repo: &str, input: &str) -> Result<Found, String> {
    let query = format!("query={SEARCH_QUERY}");
    let q = format!("q={}", search_query(topic, repo, input));
    let kind = format!("type={}", topic.search_type());
    let first = format!("first={LIMIT}");
    // 入力は`-f`で文字列のまま渡す（`-F`だと数字や`@`で始まる入力が別の意味になる）。
    let output = gh(
        cwd,
        &[
            "api", "graphql", "-f", &query, "-f", &q, "-f", &kind, "-F", &first,
        ],
    )?;
    let response: Response =
        serde_json::from_slice(&output).map_err(|err| format!("応答を解釈できません: {err}"))?;
    Ok(found(topic, response.data.search, now()))
}

fn gh(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("gh")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| format!("ghを実行できません: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let line = stderr.lines().map(str::trim).find(|l| !l.is_empty());
        return Err(line.unwrap_or("ghが失敗しました").to_string());
    }
    Ok(output.stdout)
}

/// GitHubの検索に渡す文字列。範囲は今のリポジトリに限り、入力の`repo:`などは除く。
/// 状態（`is:open`など）と並び順を指定していなければ、openを更新順に出す。
fn search_query(topic: Topic, repo: &str, input: &str) -> String {
    let words: Vec<&str> = input
        .split_whitespace()
        .filter(|word| !is_scope(word))
        .collect();
    let mut parts = vec![format!("repo:{repo}")];
    match topic {
        Topic::Issues => parts.push("is:issue".to_string()),
        Topic::Prs => parts.push("is:pr".to_string()),
        Topic::Discussions => {}
    }
    if !words.iter().any(|word| is_state(word)) {
        parts.push("is:open".to_string());
    }
    if !words
        .iter()
        .any(|word| qualifier(word).starts_with("sort:"))
    {
        parts.push("sort:updated-desc".to_string());
    }
    parts.extend(words.into_iter().map(str::to_string));
    parts.join(" ")
}

/// 否定の`-`を除いた修飾子。
fn qualifier(word: &str) -> &str {
    word.strip_prefix('-').unwrap_or(word)
}

/// 検索の範囲を広げる修飾子。
fn is_scope(word: &str) -> bool {
    let word = qualifier(word);
    ["repo:", "org:", "user:"]
        .iter()
        .any(|prefix| word.starts_with(prefix))
}

fn is_state(word: &str) -> bool {
    let word = qualifier(word);
    word.starts_with("state:")
        || ["is:open", "is:closed", "is:merged", "is:unmerged"].contains(&word)
}

#[derive(Deserialize)]
struct Response {
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    search: Search,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Search {
    issue_count: usize,
    discussion_count: usize,
    nodes: Vec<Option<Node>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    #[serde(rename = "__typename", default)]
    typename: String,
    number: Option<u64>,
    title: Option<String>,
    state: Option<String>,
    is_draft: Option<bool>,
    closed: Option<bool>,
    is_answered: Option<bool>,
    updated_at: Option<String>,
    author: Option<Login>,
    labels: Option<Labels>,
    category: Option<Named>,
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Labels {
    nodes: Vec<Option<Named>>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

/// 検索結果を候補にする。種類の違うnode（PRの検索に混ざったIssueなど）は除く。
fn found(topic: Topic, search: Search, now: i64) -> Found {
    let total = match topic {
        Topic::Discussions => search.discussion_count,
        Topic::Issues | Topic::Prs => search.issue_count,
    };
    let items: Vec<Item> = search
        .nodes
        .into_iter()
        .flatten()
        .filter_map(|node| item(topic, &node, now))
        .collect();
    Found {
        truncated: total > items.len(),
        items,
        error: None,
    }
}

/// `#123  Open    タイトル  [bug, nvim]  @author · 3日前`。番号を強調する。
fn item(topic: Topic, node: &Node, now: i64) -> Option<Item> {
    let number = node.number?;
    let (target, state) = match (topic, node.typename.as_str()) {
        (Topic::Issues, "Issue") => (
            GithubItem::Issue(number),
            match node.state.as_deref() {
                Some("CLOSED") => "Closed",
                _ => "Open",
            },
        ),
        (Topic::Prs, "PullRequest") => (
            GithubItem::Pr(number),
            match node.state.as_deref() {
                Some("MERGED") => "Merged",
                Some("CLOSED") => "Closed",
                _ if node.is_draft == Some(true) => "Draft",
                _ => "Open",
            },
        ),
        (Topic::Discussions, "Discussion") => (
            GithubItem::Discussion(number),
            if node.is_answered == Some(true) {
                "Answered"
            } else if node.closed == Some(true) {
                "Closed"
            } else {
                "Open"
            },
        ),
        _ => return None,
    };
    let head = format!("#{number}");
    let mut text = format!(
        "{head:<6} {state:<8} {}",
        sanitize(node.title.as_deref().unwrap_or("")).trim()
    );
    let tags: Vec<String> = match &node.labels {
        Some(labels) => labels
            .nodes
            .iter()
            .flatten()
            .map(|label| sanitize(&label.name))
            .collect(),
        None => node
            .category
            .iter()
            .map(|category| sanitize(&category.name))
            .collect(),
    };
    if !tags.is_empty() {
        text.push_str(&format!("  [{}]", tags.join(", ")));
    }
    let author = node
        .author
        .as_ref()
        .map_or_else(|| "ghost".to_string(), |a| sanitize(&a.login));
    let updated = ago(node.updated_at.as_deref().unwrap_or(""), now);
    text.push_str(&format!("  @{author} · {updated}"));
    let mut item = Item::new(text, Action::GitHub(target));
    item.marks = vec![(0, head.len())];
    Some(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_defaults_to_open_and_recent_in_current_repo() {
        assert_eq!(
            search_query(Topic::Issues, "octo/demo", ""),
            "repo:octo/demo is:issue is:open sort:updated-desc"
        );
        assert_eq!(
            search_query(Topic::Discussions, "octo/demo", "  idea "),
            "repo:octo/demo is:open sort:updated-desc idea"
        );
    }

    #[test]
    fn query_keeps_user_state_and_sort_but_not_scope() {
        assert_eq!(
            search_query(
                Topic::Prs,
                "octo/demo",
                "is:merged sort:created-asc repo:other/x -org:y label:bug 123"
            ),
            "repo:octo/demo is:pr is:merged sort:created-asc label:bug 123"
        );
        assert_eq!(
            search_query(Topic::Issues, "octo/demo", "-is:open"),
            "repo:octo/demo is:issue sort:updated-desc -is:open"
        );
    }

    #[test]
    fn rows_show_state_tags_and_skip_other_types() {
        let json = r#"{"data":{"search":{"issueCount":3,"discussionCount":0,"nodes":[
            {"__typename":"PullRequest","number":7,"title":"Add\u0007 x","state":"OPEN","isDraft":true,
             "updatedAt":"2026-01-01T00:00:00Z","author":{"login":"alice"},
             "labels":{"nodes":[{"name":"bug"},{"name":"nvim"}]}},
            {"__typename":"Issue","number":8,"title":"not a pr","state":"OPEN"},
            {}
        ]}}}"#;
        let response: Response = serde_json::from_str(json).unwrap();
        let found = found(Topic::Prs, response.data.search, 1_767_225_600 + 3 * 3600);
        assert!(found.truncated);
        assert_eq!(found.items.len(), 1);
        let item = &found.items[0];
        assert!(
            item.text
                .starts_with("#7     Draft    Add x  [bug, nvim]  @alice · "),
            "{}",
            item.text
        );
        assert_eq!(item.marks, vec![(0, 2)]);
        assert_eq!(item.action, Action::GitHub(GithubItem::Pr(7)));
    }

    #[test]
    fn discussion_rows_use_category_and_answered() {
        let json = r#"{"data":{"search":{"issueCount":0,"discussionCount":1,"nodes":[
            {"__typename":"Discussion","number":3,"title":"Q","closed":false,"isAnswered":true,
             "updatedAt":"2026-01-01T00:00:00Z","author":null,"category":{"name":"Q&A"}}
        ]}}}"#;
        let response: Response = serde_json::from_str(json).unwrap();
        let found = found(Topic::Discussions, response.data.search, 1_767_225_600);
        assert!(!found.truncated);
        assert!(
            found.items[0]
                .text
                .starts_with("#3     Answered Q  [Q&A]  @ghost · "),
            "{}",
            found.items[0].text
        );
    }
}
