//! PR欄のデータ型と表示ロジック。Neovim APIに依存しないためunit testで検証する。
//! PRの本文やコメントは他人が書いた未信頼の文字列なので、制御文字を除いてから表示する。

use serde::Deserialize;

use crate::harness::ci::model::{
    Fetch, display_width, format_duration, pad, parse_timestamp, truncate,
};

/// 一覧に出すPRの件数。
pub const LIST_LIMIT: usize = 10;

/// REST APIの残りがこの割合（%）を下回ったら自動更新を止める。
pub const RATE_FLOOR_PERCENT: u64 = 20;

/// `pulls`の1件。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Pull {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub user: Option<User>,
    pub head: Ref,
    pub base: Ref,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct User {
    pub login: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Ref {
    #[serde(rename = "ref")]
    pub name: String,
}

/// 詳細を取得するGraphQLのquery。connectionの件数を抑え、1回あたり1 point程度にする。
pub const DETAIL_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      number title url state isDraft body createdAt updatedAt
      mergeable reviewDecision
      author { login }
      baseRefName headRefName baseRefOid headRefOid
      additions deletions changedFiles
      commits(last: 1) { totalCount nodes { commit { statusCheckRollup { state } } } }
      files(first: 100) { totalCount nodes { path additions deletions } }
      comments(first: 100) { totalCount nodes { author { login } body createdAt } }
      reviews(first: 50) { totalCount nodes { author { login } state body submittedAt
        comments(first: 50) { totalCount nodes { path line originalLine body } } } }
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
#[serde(rename_all = "camelCase")]
pub struct DetailRepository {
    pub pull_request: Option<Detail>,
}

/// GraphQLのconnection。`nodes`が`total_count`より少なければ一部だけ取得している。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection<T> {
    #[serde(default)]
    pub total_count: usize,
    #[serde(default = "Vec::new")]
    pub nodes: Vec<T>,
}

impl<T> Default for Connection<T> {
    fn default() -> Self {
        Self {
            total_count: 0,
            nodes: Vec::new(),
        }
    }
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
    pub is_draft: bool,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub mergeable: String,
    #[serde(default)]
    pub review_decision: Option<String>,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub base_ref_name: String,
    #[serde(default)]
    pub head_ref_name: String,
    #[serde(default)]
    pub base_ref_oid: String,
    #[serde(default)]
    pub head_ref_oid: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub changed_files: u64,
    #[serde(default)]
    pub commits: Connection<CommitNode>,
    #[serde(default)]
    pub files: Connection<File>,
    #[serde(default)]
    pub comments: Connection<Comment>,
    #[serde(default)]
    pub reviews: Connection<Review>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CommitNode {
    pub commit: Commit,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    #[serde(default)]
    pub status_check_rollup: Option<Rollup>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Rollup {
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct File {
    pub path: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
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

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub submitted_at: Option<String>,
    #[serde(default)]
    pub comments: Connection<ReviewComment>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewComment {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub original_line: Option<u64>,
    #[serde(default)]
    pub body: String,
}

/// 描画した行に対応する位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrLine {
    /// `<CR>`で詳細を開くPR。
    pub number: Option<u64>,
}

/// 一覧の取得状態と、見出しに出す情報。
pub struct View<'a> {
    pub list: Option<&'a Fetch<Vec<Pull>>>,
    pub now: i64,
    pub updated_at: Option<i64>,
    /// 詳細を取得中のPR。
    pub opening: Option<u64>,
    /// API残りが少なく、自動更新を止めている。
    pub paused: bool,
}

/// REST APIの残りが下限を下回ったか。残りが分からなければ止めない。
pub fn rate_low(rate: Option<(u64, u64)>) -> bool {
    rate.is_some_and(|(remaining, limit)| remaining * 100 < limit * RATE_FLOOR_PERCENT)
}

/// 未信頼の文字列から、タブ以外の制御文字を取り除く。改行は呼び出し側で分ける。
pub fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect()
}

/// 未信頼の複数行の文字列を、表示用の行に分ける。
fn text_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| sanitize(line).replace('\t', "    "))
        .collect()
}

pub fn login(user: Option<&User>) -> String {
    user.map_or_else(|| "ghost".to_string(), |u| sanitize(&u.login))
}

/// `3時間前`のような経過時間。時刻が読めなければ`-`。
pub fn ago(time: &str, now: i64) -> String {
    parse_timestamp(time).map_or_else(
        || "-".to_string(),
        |t| format!("{}前", format_duration(now - t)),
    )
}

const COLUMNS: [&str; 6] = ["#", "State", "Title", "Author", "Branch", "Updated"];

/// 一覧のTitle列の最大表示幅。
const TITLE_WIDTH: usize = 60;

fn pull_cells(pull: &Pull, now: i64) -> [String; COLUMNS.len()] {
    [
        format!("#{}", pull.number),
        if pull.draft { "Draft" } else { "Open" }.to_string(),
        truncate(&sanitize(&pull.title), TITLE_WIDTH),
        truncate(&login(pull.user.as_ref()), 16),
        truncate(
            &format!(
                "{} → {}",
                sanitize(&pull.head.name),
                sanitize(&pull.base.name)
            ),
            40,
        ),
        ago(&pull.updated_at, now),
    ]
}

/// PR欄の行と、行ごとの位置を返す。
pub fn render(view: &View) -> Vec<(String, PrLine)> {
    let count = match view.list {
        Some(Fetch::Loaded(pulls)) => format!(" {}件", pulls.len()),
        _ => String::new(),
    };
    let mut header = format!("PR  open{count}（更新順、最大{LIST_LIMIT}件。<CR> で詳細）");
    if let Some(t) = view.updated_at {
        header.push_str(&format!("   {}前に更新", format_duration(view.now - t)));
    }
    if view.paused {
        header.push_str("   API残りが少ないため自動更新を停止中（r で更新）");
    }
    let mut lines = vec![(header, PrLine::default())];
    let message = |text: &str| (format!("  {text}"), PrLine::default());
    let pulls = match view.list {
        None | Some(Fetch::Loading) => {
            lines.push(message("取得中…"));
            return lines;
        }
        Some(Fetch::Failed(err)) => {
            lines.push(message(&format!("取得できません: {}", sanitize(err))));
            return lines;
        }
        Some(Fetch::Loaded(pulls)) => pulls,
    };
    if pulls.is_empty() {
        lines.push(message("openのPRはありません"));
        return lines;
    }
    let rows: Vec<[String; COLUMNS.len()]> =
        pulls.iter().map(|p| pull_cells(p, view.now)).collect();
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
    lines.push((format!("  {}", join(COLUMNS)), PrLine::default()));
    for (pull, row) in pulls.iter().zip(&rows) {
        let mut text = format!("  {}", join(row.each_ref().map(String::as_str)));
        if view.opening == Some(pull.number) {
            text.push_str("  取得中…");
        }
        lines.push((
            text,
            PrLine {
                number: Some(pull.number),
            },
        ));
    }
    lines
}

fn state_label(detail: &Detail) -> &'static str {
    match detail.state.as_str() {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ if detail.is_draft => "draft",
        _ => "open",
    }
}

fn review_label(decision: Option<&str>) -> &'static str {
    match decision {
        Some("APPROVED") => "承認済み",
        Some("CHANGES_REQUESTED") => "変更要求あり",
        Some("REVIEW_REQUIRED") => "レビュー待ち",
        _ => "-",
    }
}

fn mergeable_label(mergeable: &str) -> &'static str {
    match mergeable {
        "MERGEABLE" => "conflictなし",
        "CONFLICTING" => "conflictあり",
        _ => "判定中",
    }
}

fn checks_label(detail: &Detail) -> &'static str {
    let state = detail
        .commits
        .nodes
        .last()
        .and_then(|n| n.commit.status_check_rollup.as_ref())
        .map(|r| r.state.as_str());
    match state {
        Some("SUCCESS") => "✓ 成功",
        Some("FAILURE" | "ERROR") => "✗ 失敗",
        Some("PENDING" | "EXPECTED") => "● 実行中",
        Some(_) => "?",
        None => "-",
    }
}

fn review_state_label(state: &str) -> &'static str {
    match state {
        "APPROVED" => "承認",
        "CHANGES_REQUESTED" => "変更要求",
        "DISMISSED" => "取り消し",
        "PENDING" => "下書き",
        _ => "コメント",
    }
}

/// 一部だけ取得したconnectionの注記。
pub fn partial<T>(conn: &Connection<T>) -> String {
    if conn.total_count > conn.nodes.len() {
        format!(
            "（全{}件のうち先頭{}件）",
            conn.total_count,
            conn.nodes.len()
        )
    } else {
        String::new()
    }
}

/// 本文を引用として足す。空なら何も足さない。
pub fn push_body(lines: &mut Vec<String>, body: &str) {
    let body = text_lines(body);
    if body.iter().all(|l| l.trim().is_empty()) {
        return;
    }
    lines.push(String::new());
    lines.extend(body);
}

/// 詳細の行で`<CR>`を押したときに開くdiff。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// PR全体のpatch。
    Patch,
    /// 1ファイルの変更前と変更後。pathは変更後のpath。
    File(String),
}

/// diffを作るのに必要なPRの情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSource {
    pub number: u64,
    pub base_ref: String,
    pub base_oid: String,
    pub head_oid: String,
}

/// 詳細bufferの内容。`targets`は行番号（0始まり）とdiffの対応。
#[derive(Debug, Clone, PartialEq)]
pub struct DetailView {
    pub lines: Vec<String>,
    pub targets: Vec<(usize, DiffTarget)>,
    pub source: DiffSource,
}

impl DetailView {
    pub fn target_at(&self, line: usize) -> Option<&DiffTarget> {
        self.targets
            .iter()
            .find(|(l, _)| *l == line)
            .map(|(_, target)| target)
    }
}

/// 詳細をmarkdownの行にする。コメントとレビューは時刻順に並べる。
#[cfg(test)]
pub fn render_detail(detail: &Detail, now: i64) -> Vec<String> {
    detail_view(detail, now).lines
}

/// 詳細の行と、diffを開ける行の対応を作る。
pub fn detail_view(detail: &Detail, now: i64) -> DetailView {
    let mut targets = Vec::new();
    let mut lines = vec![
        format!("# #{} {}", detail.number, sanitize(&detail.title)),
        String::new(),
        format!(
            "- 状態: {}  作成: {}（{}）  {} → {}",
            state_label(detail),
            login(detail.author.as_ref()),
            ago(&detail.created_at, now),
            sanitize(&detail.head_ref_name),
            sanitize(&detail.base_ref_name),
        ),
        format!(
            "- レビュー: {}  merge: {}  CI: {}",
            review_label(detail.review_decision.as_deref()),
            mergeable_label(&detail.mergeable),
            checks_label(detail),
        ),
        format!(
            "- 変更: +{} -{}  {}ファイル  {}commit  更新: {}",
            detail.additions,
            detail.deletions,
            detail.changed_files,
            detail.commits.total_count,
            ago(&detail.updated_at, now),
        ),
        format!("- URL: {}", sanitize(&detail.url)),
        "- diff: ファイルの行で <CR> で左右に比較、「## ファイル」の行で <CR> でPR全体のpatch"
            .to_string(),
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

    lines.push(String::new());
    targets.push((lines.len(), DiffTarget::Patch));
    lines.extend([
        format!("## ファイル{}", partial(&detail.files)),
        String::new(),
    ]);
    for file in &detail.files.nodes {
        targets.push((lines.len(), DiffTarget::File(file.path.clone())));
        lines.push(format!(
            "- {}  +{} -{}",
            sanitize(&file.path),
            file.additions,
            file.deletions
        ));
    }

    // コメントとレビューを時刻順に並べる。時刻が読めないものは末尾に置く。
    let mut events: Vec<(i64, Vec<String>)> = Vec::new();
    for comment in &detail.comments.nodes {
        let mut block = vec![format!(
            "### {} がコメント（{}）",
            login(comment.author.as_ref()),
            ago(&comment.created_at, now)
        )];
        push_body(&mut block, &comment.body);
        events.push((
            parse_timestamp(&comment.created_at).unwrap_or(i64::MAX),
            block,
        ));
    }
    for review in &detail.reviews.nodes {
        let time = review.submitted_at.as_deref().unwrap_or("");
        let mut block = vec![format!(
            "### {} のレビュー: {}（{}）",
            login(review.author.as_ref()),
            review_state_label(&review.state),
            ago(time, now)
        )];
        push_body(&mut block, &review.body);
        for comment in &review.comments.nodes {
            let line = comment
                .line
                .or(comment.original_line)
                .map_or_else(String::new, |l| format!(":{l}"));
            block.push(String::new());
            block.push(format!("#### {}{line}", sanitize(&comment.path)));
            push_body(&mut block, &comment.body);
        }
        let note = partial(&review.comments);
        if !note.is_empty() {
            block.extend([String::new(), format!("行へのコメント{note}")]);
        }
        events.push((parse_timestamp(time).unwrap_or(i64::MAX), block));
    }
    events.sort_by_key(|(time, _)| *time);

    lines.extend([
        String::new(),
        format!(
            "## コメントとレビュー{}{}",
            partial(&detail.comments),
            partial(&detail.reviews)
        ),
    ]);
    if events.is_empty() {
        lines.extend([String::new(), "（なし）".to_string()]);
    }
    for (_, block) in events {
        lines.push(String::new());
        lines.extend(block);
    }
    DetailView {
        lines,
        targets,
        source: DiffSource {
            number: detail.number,
            base_ref: detail.base_ref_name.clone(),
            base_oid: detail.base_ref_oid.clone(),
            head_oid: detail.head_ref_oid.clone(),
        },
    }
}

/// `git diff --name-status -z`の1件。renameとcopyでは`old`に元のpathが入る。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameStatus {
    pub status: char,
    pub old: Option<String>,
    pub path: String,
}

/// `git diff --name-status -M -z`の出力を解析する。
pub fn parse_name_status(text: &str) -> Vec<NameStatus> {
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let mut entries = Vec::new();
    while let Some(code) = fields.next() {
        let status = code.chars().next().unwrap_or('M');
        let entry = if matches!(status, 'R' | 'C') {
            let (Some(old), Some(path)) = (fields.next(), fields.next()) else {
                break;
            };
            NameStatus {
                status,
                old: Some(old.to_string()),
                path: path.to_string(),
            }
        } else {
            let Some(path) = fields.next() else {
                break;
            };
            NameStatus {
                status,
                old: None,
                path: path.to_string(),
            }
        };
        entries.push(entry);
    }
    entries
}

/// 1ファイルの比較に使う内容。`None`はその側に存在しないこと（追加・削除）を表す。
#[derive(Debug, Clone, PartialEq)]
pub struct FilePair {
    pub path: String,
    /// 変更前のpath。renameでなければ`path`と同じ。
    pub old_path: String,
    pub before: Option<Vec<String>>,
    pub after: Option<Vec<String>>,
    /// 変更後の内容を取り出したcommit（PRのhead）。行コメントはこのcommitに対して付ける。
    pub head_oid: String,
}

/// `git show`で取り出した内容を行にする。NULを含むものはバイナリとして中身を出さない。
pub fn content_lines(bytes: &[u8]) -> Vec<String> {
    if bytes.contains(&0) {
        return vec!["（バイナリファイルのため内容は表示しません）".to_string()];
    }
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    fn pull(number: u64, title: &str, draft: bool) -> Pull {
        Pull {
            number,
            title: title.to_string(),
            draft,
            user: Some(User {
                login: "octocat".to_string(),
            }),
            head: Ref {
                name: "feat/x".to_string(),
            },
            base: Ref {
                name: "main".to_string(),
            },
            updated_at: "2029-12-31T23:00:00Z".to_string(),
        }
    }

    fn view<'a>(list: Option<&'a Fetch<Vec<Pull>>>) -> View<'a> {
        View {
            list,
            now: NOW,
            updated_at: None,
            opening: None,
            paused: false,
        }
    }

    #[test]
    fn parse_pulls_from_rest_response() {
        let json = r#"[{"number": 7, "title": "Add x", "draft": true,
            "user": {"login": "octocat"}, "head": {"ref": "feat/x"},
            "base": {"ref": "main"}, "updated_at": "2030-01-01T00:00:00Z"}]"#;
        let pulls: Vec<Pull> = serde_json::from_str(json).unwrap();
        assert_eq!(pulls[0].number, 7);
        assert!(pulls[0].draft);
        assert_eq!(pulls[0].head.name, "feat/x");
    }

    #[test]
    fn render_lists_pulls_as_table_with_numbers() {
        let list = Fetch::Loaded(vec![pull(12, "Add feature", false), pull(3, "WIP", true)]);
        let lines = render(&View {
            opening: Some(3),
            ..view(Some(&list))
        });
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(text[0], "PR  open 2件（更新順、最大10件。<CR> で詳細）");
        assert_eq!(
            text[1],
            "  #    State  Title        Author   Branch         Updated"
        );
        assert_eq!(
            text[2],
            "  #12  Open   Add feature  octocat  feat/x → main  1時間00分前"
        );
        assert_eq!(
            text[3],
            "  #3   Draft  WIP          octocat  feat/x → main  1時間00分前  取得中…"
        );
        assert_eq!(lines[2].1.number, Some(12));
        assert_eq!(lines[1].1.number, None);
    }

    #[test]
    fn render_reports_states_and_pause() {
        let lines = render(&view(None));
        assert_eq!(lines[1].0, "  取得中…");
        let failed = Fetch::Failed("HTTP 404".to_string());
        assert_eq!(
            render(&view(Some(&failed)))[1].0,
            "  取得できません: HTTP 404"
        );
        let empty = Fetch::Loaded(Vec::new());
        let lines = render(&View {
            paused: true,
            ..view(Some(&empty))
        });
        assert!(lines[0].0.ends_with("自動更新を停止中（r で更新）"));
        assert_eq!(lines[1].0, "  openのPRはありません");
    }

    #[test]
    fn rate_low_below_floor() {
        assert!(rate_low(Some((999, 5000))));
        assert!(!rate_low(Some((1000, 5000))));
        assert!(!rate_low(None));
    }

    #[test]
    fn sanitize_removes_control_characters() {
        assert_eq!(sanitize("a\u{1b}[31mb\u{7}\tc"), "a[31mb\tc");
        let list = Fetch::Loaded(vec![pull(1, "evil\u{1b}]0;x\u{7}", false)]);
        let lines = render(&view(Some(&list)));
        assert!(!lines[2].0.contains('\u{1b}'));
    }

    fn sample_detail() -> Detail {
        let json = r#"{
          "number": 7, "title": "Add x", "url": "https://example.invalid/pull/7",
          "state": "OPEN", "isDraft": false, "body": "Line 1\r\n\u001b[31mLine 2",
          "createdAt": "2029-12-31T22:00:00Z", "updatedAt": "2029-12-31T23:30:00Z",
          "mergeable": "MERGEABLE", "reviewDecision": "CHANGES_REQUESTED",
          "author": {"login": "alice"}, "baseRefName": "main", "headRefName": "feat/x",
          "additions": 10, "deletions": 2, "changedFiles": 1,
          "commits": {"totalCount": 3, "nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]},
          "files": {"totalCount": 120, "nodes": [{"path": "src/a.rs", "additions": 10, "deletions": 2}]},
          "comments": {"totalCount": 1, "nodes": [
            {"author": {"login": "bob"}, "body": "later comment", "createdAt": "2029-12-31T23:30:00Z"}]},
          "reviews": {"totalCount": 1, "nodes": [
            {"author": null, "state": "CHANGES_REQUESTED", "body": "", "submittedAt": "2029-12-31T23:00:00Z",
             "comments": {"totalCount": 1, "nodes": [{"path": "src/a.rs", "line": null, "originalLine": 4, "body": "fix"}]}}]}
        }"#;
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn render_detail_summarizes_and_orders_timeline() {
        let lines = render_detail(&sample_detail(), NOW);
        let text: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(text[0], "# #7 Add x");
        assert_eq!(
            text[2],
            "- 状態: open  作成: alice（2時間00分前）  feat/x → main"
        );
        assert_eq!(
            text[3],
            "- レビュー: 変更要求あり  merge: conflictなし  CI: ✗ 失敗"
        );
        assert_eq!(
            text[4],
            "- 変更: +10 -2  1ファイル  3commit  更新: 30分00秒前"
        );
        // 本文のCRと制御文字は表示しない。
        assert!(text.contains(&"Line 1"));
        assert!(text.contains(&"[31mLine 2"));
        assert!(text.contains(&"## ファイル（全120件のうち先頭1件）"));
        assert!(text.contains(&"- src/a.rs  +10 -2"));
        // レビュー（23:00）がコメント（23:30）より先に並ぶ。
        let review = text
            .iter()
            .position(|l| *l == "### ghost のレビュー: 変更要求（1時間00分前）")
            .unwrap();
        let comment = text
            .iter()
            .position(|l| *l == "### bob がコメント（30分00秒前）")
            .unwrap();
        assert!(review < comment);
        assert!(text.contains(&"#### src/a.rs:4"));
        assert!(
            lines
                .iter()
                .all(|l| !l.contains('\r') && !l.contains('\u{1b}'))
        );
    }

    #[test]
    fn render_detail_without_body_or_activity() {
        let detail = Detail {
            body: String::new(),
            comments: Connection::default(),
            reviews: Connection::default(),
            ..sample_detail()
        };
        let lines = render_detail(&detail, NOW);
        let text: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert!(text.contains(&"（本文なし）"));
        assert_eq!(*text.last().unwrap(), "（なし）");
    }

    #[test]
    fn parse_detail_response_with_missing_pull() {
        let json = r#"{"data": {"repository": {"pullRequest": null}}}"#;
        let response: DetailResponse = serde_json::from_str(json).unwrap();
        assert!(response.data.repository.unwrap().pull_request.is_none());
    }

    #[test]
    fn detail_view_maps_patch_and_file_lines() {
        let mut detail = sample_detail();
        detail.base_ref_oid = "b".repeat(40);
        detail.head_ref_oid = "h".repeat(40);
        let view = detail_view(&detail, NOW);
        let patch = view
            .lines
            .iter()
            .position(|l| l.starts_with("## ファイル"))
            .unwrap();
        let file = view
            .lines
            .iter()
            .position(|l| l == "- src/a.rs  +10 -2")
            .unwrap();
        assert_eq!(view.target_at(patch), Some(&DiffTarget::Patch));
        assert_eq!(
            view.target_at(file),
            Some(&DiffTarget::File("src/a.rs".to_string()))
        );
        assert_eq!(view.target_at(0), None);
        assert_eq!(
            view.source,
            DiffSource {
                number: 7,
                base_ref: "main".to_string(),
                base_oid: "b".repeat(40),
                head_oid: "h".repeat(40),
            }
        );
    }

    #[test]
    fn parse_name_status_reads_renames_and_plain_entries() {
        let text = "M\0src/a.rs\0R087\0old name.rs\0new name.rs\0A\0added.txt\0D\0gone.txt\0";
        let entries = parse_name_status(text);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].path, "src/a.rs");
        assert_eq!(entries[1].status, 'R');
        assert_eq!(entries[1].old.as_deref(), Some("old name.rs"));
        assert_eq!(entries[1].path, "new name.rs");
        assert_eq!(entries[2].status, 'A');
        assert_eq!(entries[3].status, 'D');
    }

    #[test]
    fn content_lines_hides_binary() {
        assert_eq!(content_lines(b"a\nb\n"), ["a", "b"]);
        assert_eq!(
            content_lines(b"\x89PNG\0\0"),
            ["（バイナリファイルのため内容は表示しません）"]
        );
    }
}
