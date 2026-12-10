//! IssueとPRの編集用buffer（frontmatterと本文）の組み立て・読み取りと、反映の計画。
//! Neovim APIには触れない。

use serde::Deserialize;

use super::super::comment::Kind;

/// 編集できる項目を取るquery。IssueでもPRでも同じ形で取る。
pub const FETCH_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issueOrPullRequest(number: $number) {
      __typename
      ... on Issue { title body state labels(first: 100) { nodes { name } } assignees(first: 100) { nodes { login } } milestone { title } }
      ... on PullRequest { title body state labels(first: 100) { nodes { name } } assignees(first: 100) { nodes { login } } milestone { title } }
    }
  }
}";

/// frontmatterの区切り。
pub(super) const FENCE: &str = "---";

#[derive(Debug, Deserialize)]
pub struct Response {
    pub data: Data,
}

#[derive(Debug, Deserialize)]
pub struct Data {
    pub repository: Option<Repository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    pub issue_or_pull_request: Option<Node>,
}

#[derive(Debug, Deserialize)]
pub struct Node {
    #[serde(rename = "__typename", default)]
    typename: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    labels: Option<Nodes<Named>>,
    assignees: Option<Nodes<Login>>,
    milestone: Option<Milestone>,
}

#[derive(Debug, Deserialize)]
struct Nodes<T> {
    nodes: Vec<Option<T>>,
}

#[derive(Debug, Deserialize)]
struct Named {
    name: String,
}

#[derive(Debug, Deserialize)]
struct Login {
    login: String,
}

#[derive(Debug, Deserialize)]
struct Milestone {
    title: String,
}

/// 編集できる項目。`state`は`open`・`closed`・`merged`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fields {
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub milestone: Option<String>,
    pub body: String,
}

/// frontmatterの項目。`Base`・`Draft`はPRの新規作成で、`Category`はDiscussionで、
/// `Event`はPRのreviewでだけ使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Title,
    State,
    Base,
    Draft,
    Category,
    Event,
    Labels,
    Assignees,
    Milestone,
}

impl Key {
    const ALL: [Key; 9] = [
        Key::Title,
        Key::State,
        Key::Base,
        Key::Draft,
        Key::Category,
        Key::Event,
        Key::Labels,
        Key::Assignees,
        Key::Milestone,
    ];

    /// 編集bufferの項目。並び順はこの順。
    const EDIT: [Key; 5] = [
        Key::Title,
        Key::State,
        Key::Labels,
        Key::Assignees,
        Key::Milestone,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Key::Title => "title",
            Key::State => "state",
            Key::Base => "base",
            Key::Draft => "draft",
            Key::Category => "category",
            Key::Event => "event",
            Key::Labels => "labels",
            Key::Assignees => "assignees",
            Key::Milestone => "milestone",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.name() == name)
    }
}

/// 取得した結果を項目にする。番号の指す種類が`kind`と違えばエラー。
pub fn fields(kind: Kind, node: Node) -> Result<Fields, String> {
    let expected = match kind {
        Kind::Issue => "Issue",
        Kind::Pr => "PullRequest",
    };
    if node.typename != expected {
        return Err(format!("{} ではありません", kind.name()));
    }
    Ok(Fields {
        title: node.title,
        state: node.state.to_lowercase(),
        labels: node
            .labels
            .map(|l| l.nodes.into_iter().flatten().map(|n| n.name).collect())
            .unwrap_or_default(),
        assignees: node
            .assignees
            .map(|a| a.nodes.into_iter().flatten().map(|n| n.login).collect())
            .unwrap_or_default(),
        milestone: node.milestone.map(|m| m.title),
        body: normalize_body(&node.body),
    })
}

/// 改行をLFにそろえ、末尾の空白・空行を除く。
pub(super) fn normalize_body(body: &str) -> String {
    body.replace("\r\n", "\n").trim_end().to_string()
}

/// 編集用bufferの行。
pub fn render(fields: &Fields) -> Vec<String> {
    let values: Vec<(Key, String)> = Key::EDIT
        .into_iter()
        .map(|key| (key, value(fields, key)))
        .collect();
    render_frontmatter(&values, &fields.body)
}

/// frontmatterの`key: value`を並べ、空行を挟んで本文を続ける。
pub(super) fn render_frontmatter(values: &[(Key, String)], body: &str) -> Vec<String> {
    let mut lines = vec![FENCE.to_string()];
    for (key, value) in values {
        lines.push(format!("{}: {value}", key.name()).trim_end().to_string());
    }
    lines.push(FENCE.to_string());
    lines.push(String::new());
    if !body.is_empty() {
        lines.extend(body.split('\n').map(str::to_string));
    }
    lines
}

/// frontmatterに書く値。
pub fn value(fields: &Fields, key: Key) -> String {
    match key {
        Key::Title => fields.title.clone(),
        Key::State => fields.state.clone(),
        Key::Labels => join(&fields.labels),
        Key::Assignees => join(&fields.assignees),
        Key::Milestone => fields.milestone.clone().unwrap_or_default(),
        Key::Base | Key::Draft | Key::Category | Key::Event => String::new(),
    }
}

/// `line`（0から）がfrontmatterの項目なら、その項目。
pub fn key_at(lines: &[String], line: usize) -> Option<Key> {
    if lines.first().map(String::as_str) != Some(FENCE) || line == 0 {
        return None;
    }
    let end = lines.iter().skip(1).position(|l| l == FENCE)? + 1;
    if line >= end {
        return None;
    }
    let (name, _) = lines[line].split_once(':')?;
    Key::from_name(name.trim())
}

/// 編集用bufferを読む。
pub fn parse(lines: &[String]) -> Result<Fields, String> {
    let front = Frontmatter::parse(lines, &Key::EDIT)?;
    Ok(Fields {
        title: front.get(Key::Title)?,
        state: front.get(Key::State)?.to_lowercase(),
        labels: list(&front.get(Key::Labels)?),
        assignees: list(&front.get(Key::Assignees)?),
        milestone: front.milestone()?,
        body: front.body,
    })
}

/// 読み取ったfrontmatterと本文。
pub(super) struct Frontmatter {
    values: Vec<(Key, String)>,
    pub body: String,
}

impl Frontmatter {
    /// `keys`だけを受け付けて読む。どれかが欠けていればエラー。
    pub fn parse(lines: &[String], keys: &[Key]) -> Result<Self, String> {
        if lines.first().map(String::as_str) != Some(FENCE) {
            return Err("1行目が --- ではありません".to_string());
        }
        let end = lines
            .iter()
            .skip(1)
            .position(|l| l == FENCE)
            .map(|i| i + 1)
            .ok_or("frontmatterを閉じる --- がありません")?;
        let mut values: Vec<(Key, String)> = Vec::new();
        for line in &lines[1..end] {
            if line.trim().is_empty() {
                continue;
            }
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| format!("項目として読めない行があります: {line}"))?;
            let key = Key::from_name(name.trim())
                .filter(|key| keys.contains(key))
                .ok_or_else(|| format!("知らない項目です: {}", name.trim()))?;
            if values.iter().any(|(k, _)| *k == key) {
                return Err(format!("{} が2回あります", key.name()));
            }
            values.push((key, value.trim().to_string()));
        }
        if let Some(missing) = keys
            .iter()
            .find(|key| !values.iter().any(|(k, _)| k == *key))
        {
            return Err(format!("{} の行がありません", missing.name()));
        }
        let mut body = &lines[end + 1..];
        // 区切りの後の1行の空行は、描画で入れたもの。
        if body.first().is_some_and(|l| l.trim().is_empty()) {
            body = &body[1..];
        }
        Ok(Self {
            values,
            body: normalize_body(&body.join("\n")),
        })
    }

    pub fn get(&self, key: Key) -> Result<String, String> {
        self.values
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("{} の行がありません", key.name()))
    }

    /// マイルストーン。空か`-`ならなし。
    pub fn milestone(&self) -> Result<Option<String>, String> {
        Ok(Some(self.get(Key::Milestone)?).filter(|m| !m.is_empty() && m != "-"))
    }
}

/// `a, b`を重複なく並べる。空か`-`なら空。
/// `"a, b"`のように`"`で囲んだ部分はカンマで区切らない（名前にカンマを含むラベル用）。
/// 囲んだ中の`""`は`"`1文字。`gh`の引数と同じCSVの書き方。
pub fn list(value: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                current.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => parts.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    parts.push(current);
    let mut items: Vec<String> = Vec::new();
    for item in parts.iter().map(|p| p.trim()) {
        if !item.is_empty() && item != "-" && !items.iter().any(|i| i == item) {
            items.push(item.to_string());
        }
    }
    items
}

/// `list`で読み戻せるように並べる。カンマか`"`を含む名前は`"`で囲む。
pub fn join(items: &[String]) -> String {
    items
        .iter()
        .map(|item| flag_value(item))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `gh`の`--add-label`などに渡す値。これらはCSVとして区切られるため、カンマか`"`を含む名前は
/// CSVの引用符で囲む。
pub fn flag_value(item: &str) -> String {
    if item.contains([',', '"']) {
        format!("\"{}\"", item.replace('"', "\"\""))
    } else {
        item.to_string()
    }
}

/// 反映する変更。`None`・空は変えない。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub title: Option<String>,
    pub body: Option<String>,
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
    pub add_assignees: Vec<String>,
    pub remove_assignees: Vec<String>,
    /// `Some(None)`はマイルストーンを外す。
    pub milestone: Option<Option<String>>,
    /// `open`か`closed`。
    pub state: Option<String>,
}

/// 取得時の値と編集後の値から、反映する変更を作る。
pub fn plan(base: &Fields, edited: &Fields) -> Result<Plan, String> {
    let title = edited.title.trim();
    if title.is_empty() {
        return Err("タイトルが空です".to_string());
    }
    let state = if edited.state == base.state {
        None
    } else if base.state == "merged" {
        return Err("マージ済みのPRの状態は変えられません".to_string());
    } else if edited.state == "open" || edited.state == "closed" {
        Some(edited.state.clone())
    } else {
        return Err(format!(
            "state は open か closed にしてください: {}",
            edited.state
        ));
    };
    let added = |before: &[String], after: &[String]| -> Vec<String> {
        after
            .iter()
            .filter(|item| !before.contains(item))
            .cloned()
            .collect()
    };
    Ok(Plan {
        title: (title != base.title.trim()).then(|| title.to_string()),
        body: (edited.body != base.body).then(|| edited.body.clone()),
        add_labels: added(&base.labels, &edited.labels),
        remove_labels: added(&edited.labels, &base.labels),
        add_assignees: added(&base.assignees, &edited.assignees),
        remove_assignees: added(&edited.assignees, &base.assignees),
        milestone: (edited.milestone != base.milestone).then(|| edited.milestone.clone()),
        state,
    })
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        *self == Plan::default()
    }

    /// 確認に出す変更の一覧。
    pub fn summary(&self, base: &Fields) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(title) = &self.title {
            lines.push(format!("タイトル: 「{}」→「{title}」", base.title));
        }
        if let Some(state) = &self.state {
            lines.push(format!("状態: {} → {state}", base.state));
        }
        let changes = |add: &[String], remove: &[String]| -> String {
            add.iter()
                .map(|i| format!("+{i}"))
                .chain(remove.iter().map(|i| format!("-{i}")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        if !self.add_labels.is_empty() || !self.remove_labels.is_empty() {
            lines.push(format!(
                "ラベル: {}",
                changes(&self.add_labels, &self.remove_labels)
            ));
        }
        if !self.add_assignees.is_empty() || !self.remove_assignees.is_empty() {
            lines.push(format!(
                "担当: {}",
                changes(&self.add_assignees, &self.remove_assignees)
            ));
        }
        if let Some(milestone) = &self.milestone {
            let show = |m: &Option<String>| m.clone().unwrap_or_else(|| "なし".to_string());
            lines.push(format!(
                "マイルストーン: {} → {}",
                show(&base.milestone),
                show(milestone)
            ));
        }
        if self.body.is_some() {
            lines.push("本文を変更".to_string());
        }
        lines
    }

    /// `gh {issue|pr} edit`の引数。本文はstdinで渡す。項目の変更がなければ`None`。
    pub fn edit_args(&self, kind: Kind, number: u64) -> Option<Vec<String>> {
        let mut args = Vec::new();
        if let Some(title) = &self.title {
            args.push(format!("--title={title}"));
        }
        if self.body.is_some() {
            args.extend(["--body-file".to_string(), "-".to_string()]);
        }
        let flags = [
            ("--add-label", &self.add_labels),
            ("--remove-label", &self.remove_labels),
            ("--add-assignee", &self.add_assignees),
            ("--remove-assignee", &self.remove_assignees),
        ];
        for (flag, items) in flags {
            args.extend(
                items
                    .iter()
                    .map(|item| format!("{flag}={}", flag_value(item))),
            );
        }
        match &self.milestone {
            Some(Some(milestone)) => args.push(format!("--milestone={milestone}")),
            Some(None) => args.push("--remove-milestone".to_string()),
            None => {}
        }
        if args.is_empty() {
            return None;
        }
        let mut command = vec![
            kind.path().to_string(),
            "edit".to_string(),
            number.to_string(),
        ];
        command.extend(args);
        Some(command)
    }

    /// `gh {issue|pr} {close|reopen}`の引数。状態を変えなければ`None`。
    pub fn state_args(&self, kind: Kind, number: u64) -> Option<Vec<String>> {
        let verb = match self.state.as_deref()? {
            "closed" => "close",
            _ => "reopen",
        };
        Some(vec![
            kind.path().to_string(),
            verb.to_string(),
            number.to_string(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Fields {
        Fields {
            title: "Old".to_string(),
            state: "open".to_string(),
            labels: vec!["bug".to_string(), "nvim".to_string()],
            assignees: vec!["alice".to_string()],
            milestone: Some("v1".to_string()),
            body: "line1\n\nline3".to_string(),
        }
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn render_and_parse_round_trip() {
        let rendered = render(&base());
        assert_eq!(
            rendered,
            lines(&[
                "---",
                "title: Old",
                "state: open",
                "labels: bug, nvim",
                "assignees: alice",
                "milestone: v1",
                "---",
                "",
                "line1",
                "",
                "line3",
            ])
        );
        assert_eq!(parse(&rendered), Ok(base()));
        assert!(
            plan(&base(), &parse(&rendered).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn fields_normalize_crlf_and_check_kind() {
        let node: Node = serde_json::from_str(
            r#"{"__typename":"PullRequest","title":"T","body":"a\r\nb\r\n\r\n","state":"MERGED",
                "labels":{"nodes":[{"name":"x"}]},"assignees":{"nodes":[]},"milestone":null}"#,
        )
        .unwrap();
        let fields = fields(Kind::Pr, node).unwrap();
        assert_eq!(fields.body, "a\nb");
        assert_eq!(fields.state, "merged");
        assert_eq!(fields.milestone, None);
        let node: Node = serde_json::from_str(r#"{"__typename":"Issue"}"#).unwrap();
        assert!(super::fields(Kind::Pr, node).is_err());
    }

    #[test]
    fn parse_rejects_broken_frontmatter() {
        assert!(parse(&lines(&["title: x"])).is_err());
        assert!(parse(&lines(&["---", "title: x"])).is_err());
        assert!(parse(&lines(&["---", "title: x", "foo: y", "---"])).is_err());
        assert!(
            parse(&lines(&[
                "---",
                "title: x",
                "state: open",
                "labels:",
                "assignees:",
                "---"
            ]))
            .unwrap_err()
            .contains("milestone")
        );
    }

    #[test]
    fn plan_lists_only_changes_and_builds_gh_args() {
        let mut edited = base();
        edited.title = "New".to_string();
        edited.labels = list("nvim, enhancement, nvim");
        assert_eq!(
            list(r#"bug, "needs, triage", -, "x""#),
            vec!["bug", "needs, triage", "x"]
        );
        let names = vec![
            "a".to_string(),
            "b, c".to_string(),
            r#"say "hi""#.to_string(),
        ];
        assert_eq!(join(&names), r#"a, "b, c", "say ""hi""""#);
        assert_eq!(list(&join(&names)), names);
        assert_eq!(flag_value("bug"), "bug");
        assert_eq!(flag_value("b, c"), r#""b, c""#);
        assert_eq!(flag_value(r#"say "hi""#), r#""say ""hi""""#);
        edited.assignees = list("-");
        edited.milestone = None;
        edited.body = "changed".to_string();
        edited.state = "closed".to_string();
        let plan = plan(&base(), &edited).unwrap();
        assert_eq!(
            plan.summary(&base()),
            lines(&[
                "タイトル: 「Old」→「New」",
                "状態: open → closed",
                "ラベル: +enhancement -bug",
                "担当: -alice",
                "マイルストーン: v1 → なし",
                "本文を変更",
            ])
        );
        assert_eq!(
            plan.edit_args(Kind::Issue, 12).unwrap(),
            lines(&[
                "issue",
                "edit",
                "12",
                "--title=New",
                "--body-file",
                "-",
                "--add-label=enhancement",
                "--remove-label=bug",
                "--remove-assignee=alice",
                "--remove-milestone",
            ])
        );
        assert_eq!(
            plan.state_args(Kind::Issue, 12).unwrap(),
            lines(&["issue", "close", "12"])
        );
    }

    #[test]
    fn plan_only_state_skips_edit_and_validates_state() {
        let mut edited = base();
        edited.state = "closed".to_string();
        let only_state = plan(&base(), &edited).unwrap();
        assert_eq!(only_state.edit_args(Kind::Pr, 3), None);
        assert_eq!(
            only_state.state_args(Kind::Pr, 3).unwrap(),
            lines(&["pr", "close", "3"])
        );

        edited.state = "done".to_string();
        assert!(plan(&base(), &edited).is_err());
        let mut merged = base();
        merged.state = "merged".to_string();
        let mut reopened = merged.clone();
        reopened.state = "open".to_string();
        assert!(plan(&merged, &reopened).is_err());
        edited = base();
        edited.title = "  ".to_string();
        assert!(plan(&base(), &edited).is_err());
    }

    #[test]
    fn key_at_only_inside_frontmatter() {
        let rendered = render(&base());
        assert_eq!(key_at(&rendered, 3), Some(Key::Labels));
        assert_eq!(key_at(&rendered, 0), None);
        assert_eq!(key_at(&rendered, 6), None);
        let mut body = rendered.clone();
        body.push("labels: not a field".to_string());
        assert_eq!(key_at(&body, body.len() - 1), None);
    }
}
