//! 通知欄のデータ型と表示ロジック。Neovim APIに依存しないためunit testで検証する。
//! 通知のタイトルやリポジトリ名は他人が付けた未信頼の文字列なので、制御文字を除いて表示する。

use serde::Deserialize;

use crate::harness::ci::model::{Fetch, display_width, format_duration, pad, truncate};
use crate::harness::prs::model::{ago, sanitize};

/// 1回で取得する通知の件数。
pub const LIST_LIMIT: usize = 20;

/// 通知を取る範囲。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Scope {
    /// ハーネスを開いたリポジトリの通知。
    #[default]
    Repo,
    /// 全リポジトリの通知。
    All,
}

impl Scope {
    pub fn next(self) -> Self {
        match self {
            Scope::Repo => Scope::All,
            Scope::All => Scope::Repo,
        }
    }

    /// 見出しに出す範囲と、`m`の切替先。
    pub fn label(self) -> &'static str {
        match self {
            Scope::Repo => "このリポジトリ（m で全リポジトリ）",
            Scope::All => "全リポジトリ（m でこのリポジトリ）",
        }
    }

    /// 未読の通知を取るAPIのpath。
    pub fn path(self) -> String {
        match self {
            Scope::Repo => format!("repos/{{owner}}/{{repo}}/notifications?per_page={LIST_LIMIT}"),
            Scope::All => format!("notifications?per_page={LIST_LIMIT}"),
        }
    }
}

/// `notifications`の1件。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Notification {
    pub id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub updated_at: String,
    pub subject: Subject,
    pub repository: Repository,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Subject {
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Repository {
    pub full_name: String,
}

/// 通知の対象のうち、ハーネスで詳細を開けるもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Pr(u64),
    Issue(u64),
}

impl Notification {
    /// 詳細を開ける対象。PRとIssueで、APIのURLの末尾に番号があるときだけ。
    pub fn target(&self) -> Option<Target> {
        let number = self
            .subject
            .url
            .as_deref()?
            .rsplit('/')
            .next()?
            .parse()
            .ok()?;
        match self.subject.kind.as_str() {
            "PullRequest" => Some(Target::Pr(number)),
            "Issue" => Some(Target::Issue(number)),
            _ => None,
        }
    }
}

/// 通知の理由を日本語にする。知らない理由はそのまま出す。
pub fn reason_label(reason: &str) -> String {
    match reason {
        "review_requested" => "レビュー依頼",
        "mention" => "メンション",
        "team_mention" => "チームへのメンション",
        "assign" => "担当",
        "author" => "作成者",
        "comment" => "コメント",
        "state_change" => "状態の変更",
        "ci_activity" => "CI",
        "subscribed" | "manual" => "購読",
        "security_alert" => "セキュリティ",
        "approval_requested" => "承認依頼",
        "invitation" => "招待",
        other => return sanitize(other),
    }
    .to_string()
}

/// 通知の種類を短くする。
pub fn kind_label(kind: &str) -> String {
    match kind {
        "PullRequest" => "PR",
        "CheckSuite" => "CI",
        other => return sanitize(other),
    }
    .to_string()
}

/// 描画した行に対応する位置。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationLine {
    /// `x`で既読にする通知のID。
    pub thread: Option<String>,
    /// 通知のリポジトリ（`owner/name`）。
    pub repository: Option<String>,
    /// `<CR>`で開く対象。
    pub target: Option<Target>,
}

/// 一覧の取得状態と、見出しに出す情報。
pub struct View<'a> {
    pub list: Option<&'a Fetch<Vec<Notification>>>,
    pub scope: Scope,
    pub now: i64,
    pub updated_at: Option<i64>,
    /// API残りが少なく、自動更新を止めている。
    pub paused: bool,
}

/// 一覧のTitle列の最大表示幅。
const TITLE_WIDTH: usize = 60;

/// 通知欄の行と、行ごとの位置を返す。
pub fn render(view: &View) -> Vec<(String, NotificationLine)> {
    let count = match view.list {
        Some(Fetch::Loaded(items)) => format!(" 未読{}件", items.len()),
        _ => String::new(),
    };
    let mut header = format!("通知{count}  {}  <CR> で開く  x で既読", view.scope.label());
    if let Some(t) = view.updated_at {
        header.push_str(&format!("   {}前に更新", format_duration(view.now - t)));
    }
    if view.paused {
        header.push_str("   API残りが少ないため自動更新を停止中（r で更新）");
    }
    let mut lines = vec![(header, NotificationLine::default())];
    let message = |text: &str| (format!("  {text}"), NotificationLine::default());
    let items = match view.list {
        None | Some(Fetch::Loading) => {
            lines.push(message("取得中…"));
            return lines;
        }
        Some(Fetch::Failed(err)) => {
            lines.push(message(&format!("取得できません: {}", sanitize(err))));
            return lines;
        }
        Some(Fetch::Loaded(items)) => items,
    };
    if items.is_empty() {
        lines.push(message("未読の通知はありません"));
        return lines;
    }
    let all = view.scope == Scope::All;
    let mut columns = vec!["Reason", "Type", "Title"];
    if all {
        columns.push("Repository");
    }
    columns.push("Updated");
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|n| {
            let mut row = vec![
                reason_label(&n.reason),
                kind_label(&n.subject.kind),
                truncate(&sanitize(&n.subject.title), TITLE_WIDTH),
            ];
            if all {
                row.push(truncate(&sanitize(&n.repository.full_name), 40));
            }
            row.push(ago(&n.updated_at, view.now));
            row
        })
        .collect();
    let mut widths: Vec<usize> = columns.iter().map(|c| display_width(c)).collect();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(display_width(cell));
        }
    }
    let join = |cells: &[&str]| {
        let last = cells.len() - 1;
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
    lines.push((join(&columns), NotificationLine::default()));
    for (item, row) in items.iter().zip(&rows) {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push((
            join(&cells),
            NotificationLine {
                thread: Some(item.id.clone()),
                repository: Some(item.repository.full_name.clone()),
                target: item.target(),
            },
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    fn notification(id: &str, reason: &str, kind: &str, url: Option<&str>) -> Notification {
        Notification {
            id: id.to_string(),
            reason: reason.to_string(),
            updated_at: "2029-12-31T23:00:00Z".to_string(),
            subject: Subject {
                title: format!("title {id}"),
                kind: kind.to_string(),
                url: url.map(str::to_string),
            },
            repository: Repository {
                full_name: "octo/repo".to_string(),
            },
        }
    }

    #[test]
    fn parse_notifications_from_rest_response() {
        let json = r#"[{"id": "1", "unread": true, "reason": "review_requested",
            "updated_at": "2030-01-01T00:00:00Z",
            "subject": {"title": "Add x", "type": "PullRequest",
                        "url": "https://api.example.invalid/repos/octo/repo/pulls/12"},
            "repository": {"full_name": "octo/repo"}}]"#;
        let items: Vec<Notification> = serde_json::from_str(json).unwrap();
        assert_eq!(items[0].target(), Some(Target::Pr(12)));
        assert_eq!(items[0].subject.kind, "PullRequest");
    }

    #[test]
    fn target_only_for_numbered_pulls_and_issues() {
        let pr = notification("1", "comment", "PullRequest", Some("https://x/pulls/7"));
        let issue = notification("2", "mention", "Issue", Some("https://x/issues/9"));
        let release = notification("3", "subscribed", "Release", Some("https://x/releases/5"));
        let check = notification("4", "ci_activity", "CheckSuite", None);
        assert_eq!(pr.target(), Some(Target::Pr(7)));
        assert_eq!(issue.target(), Some(Target::Issue(9)));
        assert_eq!(release.target(), None);
        assert_eq!(check.target(), None);
    }

    #[test]
    fn scope_cycles_and_selects_path() {
        assert_eq!(Scope::Repo.next(), Scope::All);
        assert_eq!(Scope::All.next(), Scope::Repo);
        assert_eq!(
            Scope::Repo.path(),
            "repos/{owner}/{repo}/notifications?per_page=20"
        );
        assert_eq!(Scope::All.path(), "notifications?per_page=20");
    }

    #[test]
    fn labels_translate_known_values_and_keep_unknown() {
        assert_eq!(reason_label("review_requested"), "レビュー依頼");
        assert_eq!(reason_label("new_reason"), "new_reason");
        assert_eq!(kind_label("PullRequest"), "PR");
        assert_eq!(kind_label("Discussion"), "Discussion");
    }

    fn view<'a>(list: Option<&'a Fetch<Vec<Notification>>>, scope: Scope) -> View<'a> {
        View {
            list,
            scope,
            now: NOW,
            updated_at: None,
            paused: false,
        }
    }

    #[test]
    fn render_lists_notifications_and_adds_repository_for_all() {
        let list = Fetch::Loaded(vec![
            notification(
                "1",
                "review_requested",
                "PullRequest",
                Some("https://x/pulls/7"),
            ),
            notification("2", "ci_activity", "CheckSuite", None),
        ]);
        let lines = render(&view(Some(&list), Scope::Repo));
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            text[0],
            "通知 未読2件  このリポジトリ（m で全リポジトリ）  <CR> で開く  x で既読"
        );
        assert_eq!(text[1], "  Reason        Type  Title    Updated");
        assert_eq!(text[2], "  レビュー依頼  PR    title 1  1時間00分前");
        assert_eq!(text[3], "  CI            CI    title 2  1時間00分前");
        assert_eq!(lines[2].1.thread.as_deref(), Some("1"));
        assert_eq!(lines[2].1.target, Some(Target::Pr(7)));
        assert_eq!(lines[3].1.target, None);
        assert_eq!(lines[1].1.thread, None);

        let lines = render(&view(Some(&list), Scope::All));
        assert_eq!(
            lines[1].0,
            "  Reason        Type  Title    Repository  Updated"
        );
        assert_eq!(
            lines[2].0,
            "  レビュー依頼  PR    title 1  octo/repo   1時間00分前"
        );
    }

    #[test]
    fn render_reports_states_and_strips_control_characters() {
        assert_eq!(render(&view(None, Scope::Repo))[1].0, "  取得中…");
        let empty = Fetch::Loaded(Vec::new());
        let lines = render(&View {
            paused: true,
            ..view(Some(&empty), Scope::Repo)
        });
        assert!(lines[0].0.ends_with("自動更新を停止中（r で更新）"));
        assert_eq!(lines[1].0, "  未読の通知はありません");
        let mut evil = notification("1", "comment", "Issue", None);
        evil.subject.title = "a\u{1b}[2Jb".to_string();
        let list = Fetch::Loaded(vec![evil]);
        let lines = render(&view(Some(&list), Scope::Repo));
        assert!(lines.iter().all(|(t, _)| !t.contains('\u{1b}')));
    }
}
