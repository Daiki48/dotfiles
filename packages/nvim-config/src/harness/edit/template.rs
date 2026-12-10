//! Issue・PRの新規作成用buffer（frontmatterと本文）の組み立て・読み取りと、
//! リポジトリのIssue・PRテンプレートの読み取り。Neovim APIには触れない。

use std::path::{Path, PathBuf};

use super::super::comment::Kind;
use super::model::{
    FENCE, Frontmatter, Key, flag_value, join, list, normalize_body, render_frontmatter,
};

/// 新規作成の内容。`base`・`draft`はPRだけで使う。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct New {
    pub title: String,
    pub base: String,
    pub draft: bool,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub milestone: Option<String>,
    pub body: String,
}

/// 作成bufferの項目。並び順はこの順。
fn keys(kind: Kind) -> &'static [Key] {
    match kind {
        Kind::Issue => &[Key::Title, Key::Labels, Key::Assignees, Key::Milestone],
        Kind::Pr => &[
            Key::Title,
            Key::Base,
            Key::Draft,
            Key::Labels,
            Key::Assignees,
            Key::Milestone,
        ],
    }
}

/// 作成用bufferの行。
pub fn render(kind: Kind, new: &New) -> Vec<String> {
    let values: Vec<(Key, String)> = keys(kind)
        .iter()
        .map(|&key| {
            let value = match key {
                Key::Title => new.title.clone(),
                Key::Base => new.base.clone(),
                Key::Draft => new.draft.to_string(),
                Key::Labels => join(&new.labels),
                Key::Assignees => join(&new.assignees),
                Key::Milestone => new.milestone.clone().unwrap_or_default(),
                Key::State | Key::Category | Key::Event => String::new(),
            };
            (key, value)
        })
        .collect();
    render_frontmatter(&values, &new.body)
}

/// 作成用bufferを読み、作成できる内容か確かめる。
pub fn parse(kind: Kind, lines: &[String]) -> Result<New, String> {
    let front = Frontmatter::parse(lines, keys(kind))?;
    let title = front.get(Key::Title)?;
    if title.is_empty() {
        return Err("タイトルが空です".to_string());
    }
    let (base, draft) = match kind {
        Kind::Issue => (String::new(), false),
        Kind::Pr => {
            let base = front.get(Key::Base)?;
            if base.is_empty() {
                return Err("base が空です".to_string());
            }
            let draft = match front.get(Key::Draft)?.to_lowercase().as_str() {
                "true" => true,
                "false" | "" => false,
                other => return Err(format!("draft は true か false にしてください: {other}")),
            };
            (base, draft)
        }
    };
    Ok(New {
        title,
        base,
        draft,
        labels: list(&front.get(Key::Labels)?),
        assignees: list(&front.get(Key::Assignees)?),
        milestone: front.milestone()?,
        body: front.body,
    })
}

impl New {
    /// 確認に出す内容。`head`はPRのhead branch。
    pub fn summary(&self, kind: Kind, head: &str) -> Vec<String> {
        let mut lines = vec![format!("タイトル: {}", self.title)];
        if kind == Kind::Pr {
            lines.push(format!("branch: {head} → {}", self.base));
            if self.draft {
                lines.push("draftとして作成".to_string());
            }
        }
        let show = |items: &[String]| {
            if items.is_empty() {
                "なし".to_string()
            } else {
                items.join(", ")
            }
        };
        lines.push(format!("ラベル: {}", show(&self.labels)));
        lines.push(format!("担当: {}", show(&self.assignees)));
        lines.push(format!(
            "マイルストーン: {}",
            self.milestone.as_deref().unwrap_or("なし")
        ));
        let count = if self.body.is_empty() {
            0
        } else {
            self.body.lines().count()
        };
        lines.push(format!("本文: {count}行"));
        lines
    }

    /// `gh {issue|pr} create`の引数。本文はstdinで渡す。
    pub fn create_args(&self, kind: Kind, head: &str) -> Vec<String> {
        let mut args = vec![
            kind.path().to_string(),
            "create".to_string(),
            format!("--title={}", self.title),
            "--body-file".to_string(),
            "-".to_string(),
        ];
        if kind == Kind::Pr {
            args.push(format!("--head={head}"));
            args.push(format!("--base={}", self.base));
            if self.draft {
                args.push("--draft".to_string());
            }
        }
        args.extend(
            self.labels
                .iter()
                .map(|l| format!("--label={}", flag_value(l))),
        );
        args.extend(
            self.assignees
                .iter()
                .map(|a| format!("--assignee={}", flag_value(a))),
        );
        if let Some(milestone) = &self.milestone {
            args.push(format!("--milestone={milestone}"));
        }
        args
    }
}

/// `gh {issue|pr} create`の出力（最後の行が作成したURL）から番号を読む。
pub fn created_number(kind: Kind, stdout: &str) -> Option<u64> {
    let segment = match kind {
        Kind::Issue => "/issues/",
        Kind::Pr => "/pull/",
    };
    let url = stdout.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let (_, rest) = url.rsplit_once(segment)?;
    rest.trim_end_matches('/').parse().ok()
}

/// リポジトリのテンプレート。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    /// 選ぶときの名前。
    pub name: String,
    pub new: New,
}

/// `dir`の中で、名前の大小を区別せずに`name`のファイルかディレクトリを探す。
fn find(dir: &Path, name: &str, want_dir: bool) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() == want_dir)
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
}

/// テンプレートを置ける場所（リポジトリ直下・`.github`・`docs`）。
fn places(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    dirs.extend(
        [".github", "docs"]
            .iter()
            .filter_map(|d| find(root, d, true)),
    );
    dirs
}

/// `root`にあるテンプレートを読む。Issueは`ISSUE_TEMPLATE/*.md`（フォーム形式のYAMLは除く）と
/// `issue_template.md`、PRは`pull_request_template.md`。読めないファイルは飛ばす。
pub fn templates(kind: Kind, root: &Path) -> Vec<Template> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let file = match kind {
        Kind::Issue => "issue_template.md",
        Kind::Pr => "pull_request_template.md",
    };
    for dir in places(root) {
        if kind == Kind::Issue
            && let Some(sub) = find(&dir, "ISSUE_TEMPLATE", true)
            && let Ok(entries) = std::fs::read_dir(sub)
        {
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                })
                .collect();
            found.sort();
            paths.extend(found);
        }
        paths.extend(find(&dir, file, false));
    }
    paths
        .iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            let stem = path.file_stem()?.to_string_lossy().into_owned();
            Some(parse_template(&stem, &text))
        })
        .collect()
}

/// テンプレートのmarkdownを読む。先頭のYAML frontmatterの`name`・`title`・`labels`・
/// `assignees`を使う。値は文字列（`a, b`）・`[a, b]`・`- a`の並びを受け付ける。
pub fn parse_template(file_stem: &str, text: &str) -> Template {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut values: Vec<(String, Vec<String>)> = Vec::new();
    let mut body_start = 0;
    if lines.first().map(|l| l.trim_end()) == Some(FENCE)
        && let Some(end) = lines.iter().skip(1).position(|l| l.trim_end() == FENCE)
    {
        let end = end + 1;
        for line in &lines[1..end] {
            if let Some(item) = line.trim_start().strip_prefix("- ") {
                // 直前の項目の並び。
                if line.starts_with([' ', '-'])
                    && let Some((_, items)) = values.last_mut()
                {
                    items.push(unquote(item));
                }
                continue;
            }
            if line.starts_with([' ', '\t', '#']) {
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                let value = value.trim();
                let items = match value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                    Some(inner) => split_items(inner),
                    None if value.is_empty() => Vec::new(),
                    None => vec![unquote(value)],
                };
                values.push((key.trim().to_string(), items));
            }
        }
        body_start = end + 1;
    }
    let get = |key: &str| -> Vec<String> {
        values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    // 文字列の`a, b`は、ラベル・担当ではカンマで区切る。
    let names = |key: &str| -> Vec<String> {
        let mut items = Vec::new();
        for item in get(key).iter().flat_map(|v| split_items(v)) {
            if !items.contains(&item) {
                items.push(item);
            }
        }
        items
    };
    let name = get("name").into_iter().next().unwrap_or_default();
    Template {
        name: if name.is_empty() {
            file_stem.to_string()
        } else {
            name
        },
        new: New {
            title: get("title").into_iter().next().unwrap_or_default(),
            labels: names("labels"),
            assignees: names("assignees"),
            body: normalize_body(lines[body_start..].join("\n").trim_start_matches('\n')),
            ..New::default()
        },
    }
}

fn split_items(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(unquote)
        .filter(|item| !item.is_empty())
        .collect()
}

/// 前後の空白と、対になった引用符を外す。
fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|v| v.strip_suffix(quote))
        {
            return inner.to_string();
        }
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn issue_render_and_parse_round_trip() {
        let new = New {
            title: "Bug".to_string(),
            labels: vec!["bug".to_string()],
            body: "steps\n\nmore".to_string(),
            ..New::default()
        };
        let rendered = render(Kind::Issue, &new);
        assert_eq!(
            rendered,
            lines(&[
                "---",
                "title: Bug",
                "labels: bug",
                "assignees:",
                "milestone:",
                "---",
                "",
                "steps",
                "",
                "more",
            ])
        );
        assert_eq!(parse(Kind::Issue, &rendered), Ok(new));
    }

    #[test]
    fn pr_parse_validates_base_and_draft() {
        let pr = |base: &str, draft: &str| {
            lines(&[
                "---",
                "title: Add",
                &format!("base: {base}"),
                &format!("draft: {draft}"),
                "labels:",
                "assignees:",
                "milestone:",
                "---",
            ])
        };
        let parsed = parse(Kind::Pr, &pr("main", "true")).unwrap();
        assert_eq!((parsed.base.as_str(), parsed.draft), ("main", true));
        assert!(!parse(Kind::Pr, &pr("main", "")).unwrap().draft);
        assert!(parse(Kind::Pr, &pr("", "false")).is_err());
        assert!(parse(Kind::Pr, &pr("main", "maybe")).is_err());
        // Issueにbaseは書けない。PRにstateも書けない。
        assert!(parse(Kind::Issue, &pr("main", "false")).is_err());
        let mut with_state = pr("main", "false");
        with_state.insert(1, "state: open".to_string());
        assert!(parse(Kind::Pr, &with_state).is_err());
    }

    #[test]
    fn parse_rejects_empty_title() {
        let empty = lines(&[
            "---",
            "title:",
            "labels:",
            "assignees:",
            "milestone:",
            "---",
        ]);
        assert!(parse(Kind::Issue, &empty).is_err());
    }

    #[test]
    fn create_args_and_summary() {
        let new = New {
            title: "Add, thing".to_string(),
            base: "main".to_string(),
            draft: true,
            labels: vec!["a".to_string(), "b, c".to_string()],
            assignees: vec!["alice".to_string()],
            milestone: Some("v1".to_string()),
            body: "x\ny".to_string(),
        };
        assert_eq!(
            new.create_args(Kind::Pr, "feat/x"),
            vec![
                "pr",
                "create",
                "--title=Add, thing",
                "--body-file",
                "-",
                "--head=feat/x",
                "--base=main",
                "--draft",
                "--label=a",
                "--label=\"b, c\"",
                "--assignee=alice",
                "--milestone=v1",
            ]
        );
        assert_eq!(
            new.summary(Kind::Pr, "feat/x"),
            vec![
                "タイトル: Add, thing",
                "branch: feat/x → main",
                "draftとして作成",
                "ラベル: a, b, c",
                "担当: alice",
                "マイルストーン: v1",
                "本文: 2行",
            ]
        );
        let issue = New {
            title: "T".to_string(),
            ..New::default()
        };
        assert_eq!(
            issue.create_args(Kind::Issue, ""),
            vec!["issue", "create", "--title=T", "--body-file", "-"]
        );
        assert_eq!(issue.summary(Kind::Issue, "").last().unwrap(), "本文: 0行");
    }

    #[test]
    fn created_number_reads_last_url() {
        let out = "Creating issue in octo/demo\n\nhttps://github.com/octo/demo/issues/42\n";
        assert_eq!(created_number(Kind::Issue, out), Some(42));
        assert_eq!(
            created_number(Kind::Pr, "https://github.com/octo/demo/pull/7"),
            Some(7)
        );
        assert_eq!(
            created_number(Kind::Pr, "https://github.com/octo/demo/issues/7"),
            None
        );
        assert_eq!(created_number(Kind::Issue, ""), None);
    }

    #[test]
    fn template_frontmatter_forms() {
        let text = "---\r\nname: Bug report\r\nabout: Report it\r\ntitle: '[BUG] '\r\nlabels: bug, \"needs triage\"\r\nassignees:\r\n  - alice\r\n  - bob\r\n---\r\n\r\n## Steps\r\n\r\n1.\r\n";
        let template = parse_template("bug", text);
        assert_eq!(template.name, "Bug report");
        assert_eq!(template.new.title, "[BUG] ");
        assert_eq!(template.new.labels, vec!["bug", "needs triage"]);
        assert_eq!(template.new.assignees, vec!["alice", "bob"]);
        assert_eq!(template.new.body, "## Steps\n\n1.");

        let flow = parse_template("x", "---\nlabels: [a, 'b']\n---\nbody");
        assert_eq!(flow.name, "x");
        assert_eq!(flow.new.labels, vec!["a", "b"]);
        assert_eq!(flow.new.body, "body");

        let plain = parse_template("pull_request_template", "## Summary\n\n- item\n");
        assert_eq!(plain.new.body, "## Summary\n\n- item");
        assert!(plain.new.labels.is_empty());
    }

    #[test]
    fn templates_found_case_insensitively() {
        let root = std::env::temp_dir().join(format!(
            "nvim-config-template-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let issue_dir = root.join(".github").join("ISSUE_TEMPLATE");
        std::fs::create_dir_all(&issue_dir).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(issue_dir.join("b.md"), "---\nname: B\n---\nb").unwrap();
        std::fs::write(issue_dir.join("a.md"), "a").unwrap();
        std::fs::write(issue_dir.join("form.yml"), "name: form").unwrap();
        std::fs::write(root.join("docs").join("PULL_REQUEST_TEMPLATE.md"), "pr").unwrap();

        let issues: Vec<String> = templates(Kind::Issue, &root)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(issues, vec!["a", "B"]);
        let prs = templates(Kind::Pr, &root);
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].new.body, "pr");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
