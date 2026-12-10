//! Issue欄のデータ型と表示ロジック。Neovim APIに依存しないためunit testで検証する。
//! Issueの本文やコメントは他人が書いた未信頼の文字列なので、制御文字を除いてから表示する。

use serde::Deserialize;

use crate::harness::ci::model::{Fetch, display_width, format_duration, pad, truncate};
use crate::harness::prs::model::{Connection, User, ago, login, partial, push_body, sanitize};

/// 一覧に出すIssueの件数。
pub const LIST_LIMIT: usize = 10;

/// 1回で取得する件数。REST APIのIssue一覧にはPRも混ざるため、多めに取ってPRを除く。
pub const FETCH_LIMIT: usize = 30;

/// `issues`の1件。PRには`pull_request`が付く。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Issue {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub comments: u64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Label {
    pub name: String,
}

/// REST APIの一覧からPRを除き、最大`LIST_LIMIT`件にする。
pub fn only_issues(items: Vec<Issue>) -> Vec<Issue> {
    items
        .into_iter()
        .filter(|item| item.pull_request.is_none())
        .take(LIST_LIMIT)
        .collect()
}

/// 詳細を取得するGraphQLのquery。1回あたり1 point程度にする。
pub const DETAIL_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      number title url state stateReason body createdAt updatedAt
      author { login }
      labels(first: 20) { nodes { name } }
      assignees(first: 10) { nodes { login } }
      milestone { title }
      comments(first: 100) { totalCount nodes { author { login } body createdAt } }
    }
  }
}";

#[derive(Debug, Deserialize)]
pub struct DetailResponse {
    pub data: DetailData,
}

#[derive(Debug, Deserialize)]
pub struct DetailData {
    pub repository: Option<DetailRepository>,
}

#[derive(Debug, Deserialize)]
pub struct DetailRepository {
    pub issue: Option<Detail>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub state_reason: Option<String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub labels: Connection<Label>,
    #[serde(default)]
    pub assignees: Connection<User>,
    #[serde(default)]
    pub milestone: Option<Milestone>,
    #[serde(default)]
    pub comments: Connection<Comment>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Milestone {
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
}

/// 描画した行に対応する位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IssueLine {
    /// `<CR>`で詳細を開くIssue。
    pub number: Option<u64>,
}

/// 一覧の取得状態と、見出しに出す情報。
pub struct View<'a> {
    pub list: Option<&'a Fetch<Vec<Issue>>>,
    pub now: i64,
    pub updated_at: Option<i64>,
    /// 詳細を取得中のIssue。
    pub opening: Option<u64>,
    /// API残りが少なく、自動更新を止めている。
    pub paused: bool,
}

const COLUMNS: [&str; 6] = ["#", "Title", "Author", "Labels", "Comments", "Updated"];

/// 一覧のTitle列の最大表示幅。
const TITLE_WIDTH: usize = 60;

fn issue_cells(issue: &Issue, now: i64) -> [String; COLUMNS.len()] {
    let labels: Vec<String> = issue.labels.iter().map(|l| sanitize(&l.name)).collect();
    [
        format!("#{}", issue.number),
        truncate(&sanitize(&issue.title), TITLE_WIDTH),
        truncate(&login(issue.user.as_ref()), 16),
        if labels.is_empty() {
            "-".to_string()
        } else {
            truncate(&labels.join(", "), 30)
        },
        issue.comments.to_string(),
        ago(&issue.updated_at, now),
    ]
}

/// Issue欄の行と、行ごとの位置を返す。
pub fn render(view: &View) -> Vec<(String, IssueLine)> {
    let count = match view.list {
        Some(Fetch::Loaded(issues)) => format!(" {}件", issues.len()),
        _ => String::new(),
    };
    let mut header = format!("Issue  open{count}（更新順、最大{LIST_LIMIT}件。<CR> で詳細）");
    if let Some(t) = view.updated_at {
        header.push_str(&format!("   {}前に更新", format_duration(view.now - t)));
    }
    if view.paused {
        header.push_str("   API残りが少ないため自動更新を停止中（r で更新）");
    }
    let mut lines = vec![(header, IssueLine::default())];
    let message = |text: &str| (format!("  {text}"), IssueLine::default());
    let issues = match view.list {
        None | Some(Fetch::Loading) => {
            lines.push(message("取得中…"));
            return lines;
        }
        Some(Fetch::Failed(err)) => {
            lines.push(message(&format!("取得できません: {}", sanitize(err))));
            return lines;
        }
        Some(Fetch::Loaded(issues)) => issues,
    };
    if issues.is_empty() {
        lines.push(message("openのIssueはありません"));
        return lines;
    }
    let rows: Vec<[String; COLUMNS.len()]> =
        issues.iter().map(|i| issue_cells(i, view.now)).collect();
    let mut widths = COLUMNS.map(display_width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(display_width(cell));
        }
    }
    let join = |cells: [&str; COLUMNS.len()]| {
        let last = COLUMNS.len() - 1;
        let mut text = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i == last {
                text.push_str(cell);
            } else {
                text.push_str(&pad(cell, widths[i]));
                text.push_str("  ");
            }
        }
        text
    };
    lines.push((format!("  {}", join(COLUMNS)), IssueLine::default()));
    for (issue, row) in issues.iter().zip(&rows) {
        let mut text = format!("  {}", join(row.each_ref().map(String::as_str)));
        if view.opening == Some(issue.number) {
            text.push_str("  取得中…");
        }
        lines.push((
            text,
            IssueLine {
                number: Some(issue.number),
            },
        ));
    }
    lines
}

fn state_label(detail: &Detail) -> &'static str {
    match (detail.state.as_str(), detail.state_reason.as_deref()) {
        ("CLOSED", Some("NOT_PLANNED")) => "closed（対応しない）",
        ("CLOSED", Some("DUPLICATE")) => "closed（重複）",
        ("CLOSED", _) => "closed（完了）",
        _ => "open",
    }
}

/// 詳細をmarkdownの行にする。コメントは時刻順（取得順）に並べる。
pub fn render_detail(detail: &Detail, now: i64) -> Vec<String> {
    let names = |items: Vec<String>| {
        if items.is_empty() {
            "-".to_string()
        } else {
            items.join(", ")
        }
    };
    let labels = names(
        detail
            .labels
            .nodes
            .iter()
            .map(|l| sanitize(&l.name))
            .collect(),
    );
    let assignees = names(
        detail
            .assignees
            .nodes
            .iter()
            .map(|u| sanitize(&u.login))
            .collect(),
    );
    let milestone = detail
        .milestone
        .as_ref()
        .map_or_else(|| "-".to_string(), |m| sanitize(&m.title));
    let mut lines = vec![
        format!("# #{} {}", detail.number, sanitize(&detail.title)),
        String::new(),
        format!(
            "- 状態: {}  作成: {}（{}）  更新: {}",
            state_label(detail),
            login(detail.author.as_ref()),
            ago(&detail.created_at, now),
            ago(&detail.updated_at, now),
        ),
        format!("- ラベル: {labels}  担当: {assignees}  マイルストーン: {milestone}"),
        format!("- URL: {}", sanitize(&detail.url)),
        "- コメント: c で書き、:w で投稿（投稿前に確認）".to_string(),
        "- 編集: e でタイトル・状態・ラベル・担当・マイルストーン・本文を書き換え、:w で反映（反映前に確認）"
            .to_string(),
        String::new(),
        "## 本文".to_string(),
    ];
    let before = lines.len();
    push_body(&mut lines, &detail.body);
    if lines.len() == before {
        lines.extend([String::new(), "（本文なし）".to_string()]);
    }
    lines.extend([
        String::new(),
        format!("## コメント{}", partial(&detail.comments)),
    ]);
    if detail.comments.nodes.is_empty() {
        lines.extend([String::new(), "（なし）".to_string()]);
    }
    for comment in &detail.comments.nodes {
        lines.push(String::new());
        lines.push(format!(
            "### {} がコメント（{}）",
            login(comment.author.as_ref()),
            ago(&comment.created_at, now)
        ));
        push_body(&mut lines, &comment.body);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    fn issue(number: u64, title: &str, labels: &[&str], pull: bool) -> Issue {
        Issue {
            number,
            title: title.to_string(),
            user: Some(User {
                login: "octocat".to_string(),
            }),
            labels: labels
                .iter()
                .map(|name| Label {
                    name: name.to_string(),
                })
                .collect(),
            comments: 2,
            updated_at: "2029-12-31T23:00:00Z".to_string(),
            pull_request: pull.then(|| serde_json::json!({"url": "x"})),
        }
    }

    fn view<'a>(list: Option<&'a Fetch<Vec<Issue>>>) -> View<'a> {
        View {
            list,
            now: NOW,
            updated_at: None,
            opening: None,
            paused: false,
        }
    }

    #[test]
    fn only_issues_drops_pull_requests_and_limits() {
        let json = r#"[
          {"number": 3, "title": "pr", "pull_request": {"url": "x"}},
          {"number": 2, "title": "bug", "labels": [{"name": "bug"}], "comments": 4}
        ]"#;
        let items: Vec<Issue> = serde_json::from_str(json).unwrap();
        let issues = only_issues(items);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 2);
        assert_eq!(issues[0].labels[0].name, "bug");

        let many = (0..40).map(|n| issue(n, "t", &[], false)).collect();
        assert_eq!(only_issues(many).len(), LIST_LIMIT);
    }

    #[test]
    fn render_lists_issues_as_table_with_numbers() {
        let list = Fetch::Loaded(vec![
            issue(21, "Fix crash", &["bug", "p1"], false),
            issue(9, "Docs", &[], false),
        ]);
        let lines = render(&View {
            opening: Some(9),
            ..view(Some(&list))
        });
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(text[0], "Issue  open 2件（更新順、最大10件。<CR> で詳細）");
        assert_eq!(
            text[1],
            "  #    Title      Author   Labels   Comments  Updated"
        );
        assert_eq!(
            text[2],
            "  #21  Fix crash  octocat  bug, p1  2         1時間00分前"
        );
        assert_eq!(
            text[3],
            "  #9   Docs       octocat  -        2         1時間00分前  取得中…"
        );
        assert_eq!(lines[2].1.number, Some(21));
        assert_eq!(lines[1].1.number, None);
    }

    #[test]
    fn render_reports_states() {
        assert_eq!(render(&view(None))[1].0, "  取得中…");
        let failed = Fetch::Failed("HTTP 410".to_string());
        assert_eq!(
            render(&view(Some(&failed)))[1].0,
            "  取得できません: HTTP 410"
        );
        let empty = Fetch::Loaded(Vec::new());
        let lines = render(&View {
            paused: true,
            ..view(Some(&empty))
        });
        assert!(lines[0].0.ends_with("自動更新を停止中（r で更新）"));
        assert_eq!(lines[1].0, "  openのIssueはありません");
    }

    fn sample_detail() -> Detail {
        let json = r#"{
          "number": 21, "title": "Fix crash", "url": "https://example.invalid/issues/21",
          "state": "CLOSED", "stateReason": "NOT_PLANNED", "body": "Steps\r\n\u001b[2Jrun",
          "createdAt": "2029-12-31T22:00:00Z", "updatedAt": "2029-12-31T23:30:00Z",
          "author": {"login": "alice"},
          "labels": {"nodes": [{"name": "bug"}]},
          "assignees": {"nodes": [{"login": "bob"}]},
          "milestone": {"title": "v1"},
          "comments": {"totalCount": 150, "nodes": [
            {"author": null, "body": "same here", "createdAt": "2029-12-31T23:00:00Z"}]}
        }"#;
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn render_detail_summarizes_metadata_and_comments() {
        let lines = render_detail(&sample_detail(), NOW);
        let text: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(text[0], "# #21 Fix crash");
        assert_eq!(
            text[2],
            "- 状態: closed（対応しない）  作成: alice（2時間00分前）  更新: 30分00秒前"
        );
        assert_eq!(text[3], "- ラベル: bug  担当: bob  マイルストーン: v1");
        assert!(text.contains(&"Steps"));
        assert!(text.contains(&"[2Jrun"));
        assert!(text.contains(&"## コメント（全150件のうち先頭1件）"));
        assert!(text.contains(&"### ghost がコメント（1時間00分前）"));
        assert!(text.contains(&"same here"));
        assert!(
            lines
                .iter()
                .all(|l| !l.contains('\r') && !l.contains('\u{1b}'))
        );
    }

    #[test]
    fn render_detail_without_body_or_comments() {
        let detail = Detail {
            body: String::new(),
            state: "OPEN".to_string(),
            state_reason: None,
            milestone: None,
            labels: Connection::default(),
            assignees: Connection::default(),
            comments: Connection::default(),
            ..sample_detail()
        };
        let lines = render_detail(&detail, NOW);
        let text: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert!(text[2].starts_with("- 状態: open"));
        assert_eq!(text[3], "- ラベル: -  担当: -  マイルストーン: -");
        assert!(text.contains(&"（本文なし）"));
        assert_eq!(*text.last().unwrap(), "（なし）");
    }

    #[test]
    fn parse_detail_response_with_missing_issue() {
        let json = r#"{"data": {"repository": {"issue": null}}}"#;
        let response: DetailResponse = serde_json::from_str(json).unwrap();
        assert!(response.data.repository.unwrap().issue.is_none());
    }
}
