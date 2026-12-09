//! Discussions欄のデータ型と表示ロジック。Neovim APIに依存しないためunit testで検証する。
//! 本文やコメントは他人が書いた未信頼の文字列なので、制御文字を除いてから表示する。

use serde::Deserialize;

use crate::harness::ci::model::{Fetch, display_width, format_duration, pad, truncate};
use crate::harness::prs::model::{Connection, User, ago, login, partial, push_body, sanitize};

/// 一覧に出すDiscussionの件数。
pub const LIST_LIMIT: usize = 10;

/// 一覧を取るGraphQLのquery。Discussionsが無効かどうかも同時に取る。
pub const LIST_QUERY: &str = "query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    hasDiscussionsEnabled
    discussions(first: 10, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number title updatedAt isAnswered
        author { login }
        category { name }
        comments { totalCount }
      }
    }
  }
}";

/// 詳細を取るGraphQLのquery。コメントと返信まで1回で取る（1 point程度）。
pub const DETAIL_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    discussion(number: $number) {
      number title url body createdAt updatedAt isAnswered
      author { login }
      category { name }
      comments(first: 50) {
        totalCount
        nodes {
          author { login } body createdAt isAnswer
          replies(first: 20) { totalCount nodes { author { login } body createdAt } }
        }
      }
    }
  }
}";

#[derive(Debug, Deserialize)]
pub struct Response<T> {
    pub data: Data<T>,
}

#[derive(Debug, Deserialize)]
pub struct Data<T> {
    pub repository: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRepository {
    #[serde(default)]
    pub has_discussions_enabled: bool,
    #[serde(default)]
    pub discussions: Connection<Discussion>,
}

#[derive(Debug, Deserialize)]
pub struct DetailRepository {
    pub discussion: Option<Detail>,
}

/// 一覧の取得結果。
#[derive(Debug, Clone, PartialEq)]
pub enum Listing {
    /// リポジトリでDiscussionsが無効。
    Disabled,
    Items(Vec<Discussion>),
}

impl From<ListRepository> for Listing {
    fn from(repository: ListRepository) -> Self {
        if repository.has_discussions_enabled {
            Listing::Items(repository.discussions.nodes)
        } else {
            Listing::Disabled
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Discussion {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub is_answered: Option<bool>,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub category: Option<Category>,
    #[serde(default)]
    pub comments: Count,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Category {
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Count {
    #[serde(default)]
    pub total_count: u64,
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
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub is_answered: Option<bool>,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub category: Option<Category>,
    #[serde(default)]
    pub comments: Connection<Comment>,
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
    #[serde(default)]
    pub is_answer: bool,
    #[serde(default)]
    pub replies: Connection<Reply>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
}

/// 描画した行に対応する位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscussionLine {
    /// `<CR>`で詳細を開くDiscussion。
    pub number: Option<u64>,
}

/// 一覧の取得状態と、見出しに出す情報。
pub struct View<'a> {
    pub list: Option<&'a Fetch<Listing>>,
    pub now: i64,
    pub updated_at: Option<i64>,
    /// 詳細を取得中のDiscussion。
    pub opening: Option<u64>,
}

const COLUMNS: [&str; 6] = ["#", "Title", "Category", "Author", "Comments", "Updated"];
/// 一覧のTitle列の最大表示幅。
const TITLE_WIDTH: usize = 60;

fn answered(flag: Option<bool>) -> &'static str {
    match flag {
        Some(true) => "（回答済み）",
        _ => "",
    }
}

fn cells(item: &Discussion, now: i64) -> [String; COLUMNS.len()] {
    [
        format!("#{}", item.number),
        truncate(
            &format!("{}{}", sanitize(&item.title), answered(item.is_answered)),
            TITLE_WIDTH,
        ),
        truncate(
            &item
                .category
                .as_ref()
                .map_or_else(|| "-".to_string(), |c| sanitize(&c.name)),
            20,
        ),
        truncate(&login(item.author.as_ref()), 16),
        item.comments.total_count.to_string(),
        ago(&item.updated_at, now),
    ]
}

/// Discussions欄の行と、行ごとの位置を返す。
pub fn render(view: &View) -> Vec<(String, DiscussionLine)> {
    let count = match view.list {
        Some(Fetch::Loaded(Listing::Items(items))) => format!(" {}件", items.len()),
        _ => String::new(),
    };
    let mut header = format!("Discussions{count}（更新順、最大{LIST_LIMIT}件。<CR> で詳細）");
    if let Some(t) = view.updated_at {
        header.push_str(&format!("   {}前に更新", format_duration(view.now - t)));
    }
    let mut lines = vec![(header, DiscussionLine::default())];
    let message = |text: &str| (format!("  {text}"), DiscussionLine::default());
    let items = match view.list {
        None | Some(Fetch::Loading) => {
            lines.push(message("取得中…"));
            return lines;
        }
        Some(Fetch::Failed(err)) => {
            lines.push(message(&format!("取得できません: {}", sanitize(err))));
            return lines;
        }
        Some(Fetch::Loaded(Listing::Disabled)) => {
            lines.push(message("このリポジトリではDiscussionsが無効です"));
            return lines;
        }
        Some(Fetch::Loaded(Listing::Items(items))) => items,
    };
    if items.is_empty() {
        lines.push(message("Discussionはありません"));
        return lines;
    }
    let rows: Vec<[String; COLUMNS.len()]> =
        items.iter().map(|item| cells(item, view.now)).collect();
    let mut widths = COLUMNS.map(display_width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(display_width(cell));
        }
    }
    let join = |cells: [&str; COLUMNS.len()]| {
        let last = COLUMNS.len() - 1;
        let mut text = String::from("  ");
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
    lines.push((join(COLUMNS), DiscussionLine::default()));
    for (item, row) in items.iter().zip(&rows) {
        let mut text = join(row.each_ref().map(String::as_str));
        if view.opening == Some(item.number) {
            text.push_str("  取得中…");
        }
        lines.push((
            text,
            DiscussionLine {
                number: Some(item.number),
            },
        ));
    }
    lines
}

/// 詳細をmarkdownの行にする。コメントは時刻順に並べ、返信はその下に続ける。
pub fn render_detail(detail: &Detail, now: i64) -> Vec<String> {
    let category = detail
        .category
        .as_ref()
        .map_or_else(|| "-".to_string(), |c| sanitize(&c.name));
    let mut lines = vec![
        format!("# #{} {}", detail.number, sanitize(&detail.title)),
        String::new(),
        format!(
            "- カテゴリ: {category}{}  作成: {}（{}）  更新: {}",
            answered(detail.is_answered),
            login(detail.author.as_ref()),
            ago(&detail.created_at, now),
            ago(&detail.updated_at, now),
        ),
        format!("- URL: {}", sanitize(&detail.url)),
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
            "### {} がコメント（{}）{}",
            login(comment.author.as_ref()),
            ago(&comment.created_at, now),
            if comment.is_answer {
                "  ✓ 回答"
            } else {
                ""
            }
        ));
        push_body(&mut lines, &comment.body);
        for reply in &comment.replies.nodes {
            lines.push(String::new());
            lines.push(format!(
                "#### ↳ {} が返信（{}）",
                login(reply.author.as_ref()),
                ago(&reply.created_at, now)
            ));
            push_body(&mut lines, &reply.body);
        }
        let shown = comment.replies.nodes.len();
        if comment.replies.total_count > shown {
            lines.extend([
                String::new(),
                format!(
                    "（返信は{}件中{shown}件を表示）",
                    comment.replies.total_count
                ),
            ]);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    fn view<'a>(list: Option<&'a Fetch<Listing>>) -> View<'a> {
        View {
            list,
            now: NOW,
            updated_at: None,
            opening: None,
        }
    }

    #[test]
    fn parse_list_response_and_disabled_repository() {
        let json = r#"{"data": {"repository": {"hasDiscussionsEnabled": true,
            "discussions": {"nodes": [{"number": 4, "title": "How?", "updatedAt": "2029-12-31T23:00:00Z",
              "isAnswered": true, "author": {"login": "octocat"}, "category": {"name": "Q&A"},
              "comments": {"totalCount": 3}}]}}}}"#;
        let response: Response<ListRepository> = serde_json::from_str(json).unwrap();
        let listing = Listing::from(response.data.repository.unwrap());
        let Listing::Items(items) = &listing else {
            panic!("expected items");
        };
        assert_eq!(items[0].number, 4);
        assert_eq!(items[0].comments.total_count, 3);

        let json = r#"{"data": {"repository": {"hasDiscussionsEnabled": false,
            "discussions": {"nodes": []}}}}"#;
        let response: Response<ListRepository> = serde_json::from_str(json).unwrap();
        assert_eq!(
            Listing::from(response.data.repository.unwrap()),
            Listing::Disabled
        );
    }

    #[test]
    fn render_lists_discussions_and_states() {
        let item = Discussion {
            number: 4,
            title: "How?".to_string(),
            updated_at: "2029-12-31T23:00:00Z".to_string(),
            is_answered: Some(true),
            author: Some(User {
                login: "octocat".to_string(),
            }),
            category: Some(Category {
                name: "Q&A".to_string(),
            }),
            comments: Count { total_count: 3 },
        };
        let list = Fetch::Loaded(Listing::Items(vec![item]));
        let lines = render(&View {
            opening: Some(4),
            ..view(Some(&list))
        });
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            text,
            [
                "Discussions 1件（更新順、最大10件。<CR> で詳細）",
                "  #   Title             Category  Author   Comments  Updated",
                "  #4  How?（回答済み）  Q&A       octocat  3         1時間00分前  取得中…",
            ]
        );
        assert_eq!(lines[2].1.number, Some(4));
        assert_eq!(lines[1].1.number, None);

        let disabled = Fetch::Loaded(Listing::Disabled);
        assert_eq!(
            render(&view(Some(&disabled)))[1].0,
            "  このリポジトリではDiscussionsが無効です"
        );
        assert_eq!(render(&view(None))[1].0, "  取得中…");
    }

    #[test]
    fn render_detail_shows_answer_and_replies() {
        let json = r#"{"data": {"repository": {"discussion": {
            "number": 4, "title": "How?", "url": "https://example.invalid/d/4",
            "body": "question", "createdAt": "2029-12-31T22:00:00Z", "updatedAt": "2029-12-31T23:00:00Z",
            "isAnswered": true, "author": {"login": "octocat"}, "category": {"name": "Q&A"},
            "comments": {"totalCount": 1, "nodes": [{"author": {"login": "hubot"}, "body": "do x\u001b[2J",
              "createdAt": "2029-12-31T23:00:00Z", "isAnswer": true,
              "replies": {"totalCount": 3, "nodes": [{"author": null, "body": "thanks", "createdAt": "2029-12-31T23:30:00Z"}]}}]}}}}}"#;
        let response: Response<DetailRepository> = serde_json::from_str(json).unwrap();
        let detail = response.data.repository.unwrap().discussion.unwrap();
        let lines = render_detail(&detail, NOW);
        assert_eq!(lines[0], "# #4 How?");
        assert!(lines[2].starts_with("- カテゴリ: Q&A（回答済み）  作成: octocat（2時間00分前）"));
        assert!(lines.contains(&"### hubot がコメント（1時間00分前）  ✓ 回答".to_string()));
        assert!(lines.contains(&"#### ↳ ghost が返信（30分00秒前）".to_string()));
        assert!(lines.contains(&"（返信は3件中1件を表示）".to_string()));
        assert!(lines.iter().all(|l| !l.contains('\u{1b}')));
    }
}
