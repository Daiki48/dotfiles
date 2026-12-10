//! PRのreview用buffer（frontmatterのevent・本文・下書きの行コメント）の組み立て・読み取りと、
//! 送信するJSONの組み立て。Neovim APIには触れない。
//!
//! 下書きの行コメントは、本文の後に`<!-- harness:comment {head|base} {path}:{行} -->`の行で
//! 区切って並べる。区切りの行ごと消せば、そのコメントは送らない。

use serde_json::{Value, json};

use super::super::model::{Frontmatter, Key, render_frontmatter};

const MARK_START: &str = "<!-- harness:comment ";
const MARK_END: &str = " -->";

/// diffのどちら側の行か。`Left`は変更前（merge base）、`Right`は変更後（head）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    /// bufferに書く名前。diffのpaneの名前と同じ。
    pub fn label(self) -> &'static str {
        match self {
            Side::Left => "base",
            Side::Right => "head",
        }
    }

    fn from_label(label: &str) -> Option<Self> {
        match label {
            "base" => Some(Side::Left),
            "head" => Some(Side::Right),
            _ => None,
        }
    }

    fn api(self) -> &'static str {
        match self {
            Side::Left => "LEFT",
            Side::Right => "RIGHT",
        }
    }
}

/// 行コメント。`start`は複数行のときの最初の行（1始まり）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineComment {
    pub path: String,
    pub side: Side,
    pub start: Option<u64>,
    pub line: u64,
    pub body: String,
}

impl LineComment {
    /// 行の範囲。1行なら`12`、複数行なら`10-12`。
    pub fn range(&self) -> String {
        match self.start {
            Some(start) => format!("{start}-{}", self.line),
            None => self.line.to_string(),
        }
    }

    /// 確認や案内に出す位置。
    pub fn location(&self) -> String {
        format!("{}:{}（{}）", self.path, self.range(), self.side.label())
    }

    fn marker(&self) -> String {
        format!(
            "{MARK_START}{} {}:{}{MARK_END}",
            self.side.label(),
            self.path,
            self.range()
        )
    }
}

/// 選んだ行の範囲から、行コメントの位置を作る。`first`・`last`は1始まりで順不同。
pub fn span(first: u64, last: u64) -> (Option<u64>, u64) {
    let (start, end) = if first <= last {
        (first, last)
    } else {
        (last, first)
    };
    ((start != end).then_some(start), end)
}

/// reviewの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Comment,
    Approve,
    RequestChanges,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::Comment => "comment",
            Event::Approve => "approve",
            Event::RequestChanges => "request_changes",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Event::Comment, Event::Approve, Event::RequestChanges]
            .into_iter()
            .find(|event| event.name() == name)
    }

    fn api(self) -> &'static str {
        match self {
            Event::Comment => "COMMENT",
            Event::Approve => "APPROVE",
            Event::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// 送るreview。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub event: Event,
    pub body: String,
    pub comments: Vec<LineComment>,
}

/// review用bufferの行。
pub fn render(review: &Review) -> Vec<String> {
    let mut lines = render_frontmatter(&[(Key::Event, review.event.name().to_string())], "");
    if !review.body.is_empty() {
        lines.extend(review.body.split('\n').map(str::to_string));
    }
    for comment in &review.comments {
        lines.push(String::new());
        lines.push(comment.marker());
        lines.extend(comment.body.split('\n').map(str::to_string));
    }
    lines
}

/// 区切りの行なら、そのコメントの位置（本文は空）。
fn parse_marker(line: &str) -> Option<Result<LineComment, String>> {
    let inner = line
        .trim()
        .strip_prefix(MARK_START)?
        .strip_suffix(MARK_END)?;
    let bad = || format!("行コメントの区切りを読めません: {line}");
    let parsed = (|| {
        let (side, rest) = inner.split_once(' ')?;
        let side = Side::from_label(side)?;
        let (path, range) = rest.rsplit_once(':')?;
        let (start, line) = match range.split_once('-') {
            Some((start, end)) => (Some(start.parse().ok()?), end.parse().ok()?),
            None => (None, range.parse().ok()?),
        };
        if path.is_empty() || line == 0 || start.is_some_and(|s| s == 0 || s >= line) {
            return None;
        }
        Some(LineComment {
            path: path.to_string(),
            side,
            start,
            line,
            body: String::new(),
        })
    })();
    Some(parsed.ok_or_else(bad))
}

/// review用bufferを読み、送れる内容か確かめる。
pub fn parse(lines: &[String]) -> Result<Review, String> {
    let front = Frontmatter::parse(lines, &[Key::Event])?;
    let event_name = front.get(Key::Event)?.to_lowercase();
    let event = Event::from_name(&event_name).ok_or_else(|| {
        format!("event は comment・approve・request_changes のどれかにしてください: {event_name}")
    })?;
    let mut body: Vec<&str> = Vec::new();
    let mut comments: Vec<(LineComment, Vec<&str>)> = Vec::new();
    for line in front.body.split('\n') {
        if let Some(marker) = parse_marker(line) {
            comments.push((marker?, Vec::new()));
        } else if let Some((_, text)) = comments.last_mut() {
            text.push(line);
        } else {
            body.push(line);
        }
    }
    let join = |text: &[&str]| text.join("\n").trim().to_string();
    let comments = comments
        .into_iter()
        .map(|(comment, text)| {
            let body = join(&text);
            if body.is_empty() {
                return Err(format!("行コメントが空です: {}", comment.location()));
            }
            Ok(LineComment { body, ..comment })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let review = Review {
        event,
        body: join(&body),
        comments,
    };
    match review.event {
        Event::RequestChanges if review.body.is_empty() => {
            Err("request_changes には本文を書いてください".to_string())
        }
        Event::Comment if review.body.is_empty() && review.comments.is_empty() => {
            Err("本文も行コメントもありません".to_string())
        }
        _ => Ok(review),
    }
}

impl Review {
    /// 確認に出す内容。
    pub fn summary(&self) -> Vec<String> {
        let lines_of = |text: &str| {
            if text.is_empty() {
                0
            } else {
                text.lines().count()
            }
        };
        let mut lines = vec![
            format!("種類: {}", self.event.name()),
            format!("本文: {}行", lines_of(&self.body)),
            format!("行コメント: {}件", self.comments.len()),
        ];
        lines.extend(self.comments.iter().map(|c| format!("  {}", c.location())));
        lines
    }

    /// `POST /repos/{owner}/{repo}/pulls/{number}/reviews`へstdinで渡すJSON。
    pub fn payload(&self, commit: &str) -> Value {
        let comments: Vec<Value> = self
            .comments
            .iter()
            .map(|c| {
                let mut value = json!({
                    "path": c.path,
                    "body": c.body,
                    "line": c.line,
                    "side": c.side.api(),
                });
                if let Some(start) = c.start {
                    value["start_line"] = json!(start);
                    value["start_side"] = json!(c.side.api());
                }
                value
            })
            .collect();
        json!({
            "commit_id": commit,
            "event": self.event.api(),
            "body": self.body,
            "comments": comments,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| l.to_string()).collect()
    }

    fn comment(path: &str, side: Side, start: Option<u64>, line: u64, body: &str) -> LineComment {
        LineComment {
            path: path.to_string(),
            side,
            start,
            line,
            body: body.to_string(),
        }
    }

    fn review() -> Review {
        Review {
            event: Event::Comment,
            body: "Looks good.\n\nSome notes.".to_string(),
            comments: vec![
                comment("src/a.rs", Side::Right, None, 12, "nit"),
                comment("dir/b c:d.rs", Side::Left, Some(3), 5, "why\n\nremoved?"),
            ],
        }
    }

    #[test]
    fn render_and_parse_round_trip() {
        let rendered = render(&review());
        assert_eq!(
            rendered,
            lines(&[
                "---",
                "event: comment",
                "---",
                "",
                "Looks good.",
                "",
                "Some notes.",
                "",
                "<!-- harness:comment head src/a.rs:12 -->",
                "nit",
                "",
                "<!-- harness:comment base dir/b c:d.rs:3-5 -->",
                "why",
                "",
                "removed?",
            ])
        );
        assert_eq!(parse(&rendered), Ok(review()));
    }

    #[test]
    fn removing_a_marker_section_drops_the_comment() {
        let mut rendered = render(&review());
        rendered.truncate(10);
        let parsed = parse(&rendered).unwrap();
        assert_eq!(parsed.comments.len(), 1);
        assert_eq!(parsed.comments[0].path, "src/a.rs");
    }

    #[test]
    fn parse_validates_event_body_and_markers() {
        let with = |event: &str, rest: &[&str]| {
            let mut l = lines(&["---", &format!("event: {event}"), "---", ""]);
            l.extend(lines(rest));
            l
        };
        assert!(parse(&with("approve", &[])).is_ok());
        assert_eq!(parse(&with("APPROVE", &[])).unwrap().event, Event::Approve);
        assert!(parse(&with("comment", &[])).is_err());
        assert!(parse(&with("request_changes", &[])).is_err());
        assert!(parse(&with("request_changes", &["fix"])).is_ok());
        assert!(parse(&with("merge", &["x"])).is_err());
        // 空の行コメント・読めない区切りは送らない。
        assert!(
            parse(&with(
                "comment",
                &["<!-- harness:comment head a.rs:1 -->", ""]
            ))
            .is_err()
        );
        assert!(
            parse(&with(
                "comment",
                &["<!-- harness:comment side a.rs:1 -->", "x"]
            ))
            .is_err()
        );
        assert!(
            parse(&with(
                "comment",
                &["<!-- harness:comment head a.rs:5-3 -->", "x"]
            ))
            .is_err()
        );
        assert!(
            parse(&with(
                "comment",
                &["<!-- harness:comment head a.rs:0 -->", "x"]
            ))
            .is_err()
        );
    }

    #[test]
    fn span_orders_and_collapses_single_line() {
        assert_eq!(span(7, 7), (None, 7));
        assert_eq!(span(9, 4), (Some(4), 9));
    }

    #[test]
    fn summary_and_payload() {
        let review = review();
        assert_eq!(
            review.summary(),
            vec![
                "種類: comment",
                "本文: 3行",
                "行コメント: 2件",
                "  src/a.rs:12（head）",
                "  dir/b c:d.rs:3-5（base）",
            ]
        );
        assert_eq!(
            review.payload("abc"),
            json!({
                "commit_id": "abc",
                "event": "COMMENT",
                "body": "Looks good.\n\nSome notes.",
                "comments": [
                    { "path": "src/a.rs", "body": "nit", "line": 12, "side": "RIGHT" },
                    {
                        "path": "dir/b c:d.rs", "body": "why\n\nremoved?", "line": 5,
                        "side": "LEFT", "start_line": 3, "start_side": "LEFT"
                    },
                ],
            })
        );
    }
}
