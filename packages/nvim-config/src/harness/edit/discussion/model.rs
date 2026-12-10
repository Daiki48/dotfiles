//! Discussionの編集用buffer（frontmatterと本文）の組み立て・読み取りと、反映するGraphQLの組み立て。
//! `gh`にDiscussionsの専用コマンドがないため、GraphQLのmutationで反映する。Neovim APIには触れない。

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::model::{Frontmatter, Key, normalize_body, render_frontmatter};

/// 編集できる項目と、反映に使うnode IDを取るquery。
pub const FETCH_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    discussion(number: $number) { id title body category { id name } }
    discussionCategories(first: 100) { nodes { id name } }
  }
}";

/// 項目を変えるmutation。渡さなかった変数の項目は変えない。
pub const UPDATE_MUTATION: &str = "mutation($id: ID!, $title: String, $body: String, $categoryId: ID) {
  updateDiscussion(input: {discussionId: $id, title: $title, body: $body, categoryId: $categoryId}) {
    discussion { number }
  }
}";

/// コメントを投稿するmutation。
pub const COMMENT_MUTATION: &str = "mutation($id: ID!, $body: String!) {
  addDiscussionComment(input: {discussionId: $id, body: $body}) { comment { url } }
}";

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
    pub discussion: Option<Node>,
    #[serde(default)]
    pub discussion_categories: Categories,
}

#[derive(Debug, Deserialize)]
pub struct Node {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    category: Option<Category>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Categories {
    #[serde(default)]
    nodes: Vec<Option<Category>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Category {
    pub id: String,
    pub name: String,
}

/// 編集できる項目。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fields {
    pub title: String,
    pub category: String,
    pub body: String,
}

/// 取得した結果。`id`はDiscussionのnode ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub id: String,
    pub fields: Fields,
    pub categories: Vec<Category>,
}

/// 取得結果を読む。
pub fn fetched(number: u64, response: Response) -> Result<Fetched, String> {
    let repository = response
        .data
        .repository
        .ok_or("リポジトリが見つかりません")?;
    let node = repository
        .discussion
        .ok_or_else(|| format!("Discussion #{number} が見つかりません"))?;
    Ok(Fetched {
        id: node.id,
        fields: Fields {
            title: node.title,
            category: node.category.map(|c| c.name).unwrap_or_default(),
            body: normalize_body(&node.body),
        },
        categories: repository
            .discussion_categories
            .nodes
            .into_iter()
            .flatten()
            .collect(),
    })
}

const KEYS: [Key; 2] = [Key::Title, Key::Category];

/// 編集用bufferの行。
pub fn render(fields: &Fields) -> Vec<String> {
    render_frontmatter(
        &[
            (Key::Title, fields.title.clone()),
            (Key::Category, fields.category.clone()),
        ],
        &fields.body,
    )
}

/// 編集用bufferを読む。
pub fn parse(lines: &[String]) -> Result<Fields, String> {
    let front = Frontmatter::parse(lines, &KEYS)?;
    Ok(Fields {
        title: front.get(Key::Title)?,
        category: front.get(Key::Category)?,
        body: front.body,
    })
}

/// 反映する変更。`None`は変えない。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub title: Option<String>,
    pub body: Option<String>,
    /// 変更後のカテゴリ（IDと名前）。
    pub category: Option<Category>,
}

/// 取得時の値と編集後の値から、反映する変更を作る。カテゴリは名前からIDを引く。
pub fn plan(base: &Fields, edited: &Fields, categories: &[Category]) -> Result<Plan, String> {
    let title = edited.title.trim();
    if title.is_empty() {
        return Err("タイトルが空です".to_string());
    }
    let category = if edited.category == base.category {
        None
    } else {
        let found = categories
            .iter()
            .find(|c| c.name == edited.category)
            .ok_or_else(|| format!("カテゴリが見つかりません: {}", edited.category))?;
        Some(found.clone())
    };
    Ok(Plan {
        title: (title != base.title.trim()).then(|| title.to_string()),
        body: (edited.body != base.body).then(|| edited.body.clone()),
        category,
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
        if let Some(category) = &self.category {
            lines.push(format!("カテゴリ: {} → {}", base.category, category.name));
        }
        if self.body.is_some() {
            lines.push("本文を変更".to_string());
        }
        lines
    }

    /// `gh api graphql --input -`へstdinで渡すJSON。本文をコマンドラインに出さない。
    pub fn payload(&self, id: &str) -> Value {
        let mut variables = Map::new();
        variables.insert("id".to_string(), json!(id));
        if let Some(title) = &self.title {
            variables.insert("title".to_string(), json!(title));
        }
        if let Some(body) = &self.body {
            variables.insert("body".to_string(), json!(body));
        }
        if let Some(category) = &self.category {
            variables.insert("categoryId".to_string(), json!(category.id));
        }
        json!({ "query": UPDATE_MUTATION, "variables": variables })
    }
}

/// コメントを投稿するJSON。
pub fn comment_payload(id: &str, body: &str) -> Value {
    json!({ "query": COMMENT_MUTATION, "variables": { "id": id, "body": body } })
}

/// コメント投稿の応答から、投稿したコメントのURLを読む。
pub fn comment_url(stdout: &str) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(stdout).map_err(|err| format!("応答を解釈できません: {err}"))?;
    value["data"]["addDiscussionComment"]["comment"]["url"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "応答にコメントのURLがありません".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| l.to_string()).collect()
    }

    fn base() -> Fields {
        Fields {
            title: "Idea".to_string(),
            category: "General".to_string(),
            body: "line1\n\nline3".to_string(),
        }
    }

    fn categories() -> Vec<Category> {
        ["General", "Q&A"]
            .iter()
            .enumerate()
            .map(|(i, name)| Category {
                id: format!("DIC_{i}"),
                name: name.to_string(),
            })
            .collect()
    }

    #[test]
    fn fetched_reads_id_category_and_crlf_body() {
        let response: Response = serde_json::from_value(json!({
            "data": { "repository": {
                "discussion": {
                    "id": "D_1", "title": "Idea", "body": "a\r\nb\r\n",
                    "category": { "id": "DIC_0", "name": "General" }
                },
                "discussionCategories": { "nodes": [
                    { "id": "DIC_0", "name": "General" }, null
                ] }
            } }
        }))
        .unwrap();
        let fetched = fetched(3, response).unwrap();
        assert_eq!(fetched.id, "D_1");
        assert_eq!(fetched.fields.category, "General");
        assert_eq!(fetched.fields.body, "a\nb");
        assert_eq!(fetched.categories.len(), 1);

        let missing: Response =
            serde_json::from_value(json!({ "data": { "repository": { "discussion": null } } }))
                .unwrap();
        assert!(fetched_err(missing).contains("#3"));
    }

    fn fetched_err(response: Response) -> String {
        fetched(3, response).unwrap_err()
    }

    #[test]
    fn render_and_parse_round_trip() {
        let rendered = render(&base());
        assert_eq!(
            rendered,
            lines(&[
                "---",
                "title: Idea",
                "category: General",
                "---",
                "",
                "line1",
                "",
                "line3",
            ])
        );
        assert_eq!(parse(&rendered), Ok(base()));
        assert!(
            plan(&base(), &parse(&rendered).unwrap(), &categories())
                .unwrap()
                .is_empty()
        );
        // Issueの項目は書けない。
        let mut with_labels = rendered.clone();
        with_labels.insert(2, "labels: bug".to_string());
        assert!(parse(&with_labels).is_err());
    }

    #[test]
    fn plan_resolves_category_and_builds_payload() {
        let edited = Fields {
            title: " New ".to_string(),
            category: "Q&A".to_string(),
            body: "changed".to_string(),
        };
        let plan = plan(&base(), &edited, &categories()).unwrap();
        assert_eq!(
            plan.summary(&base()),
            vec![
                "タイトル: 「Idea」→「New」",
                "カテゴリ: General → Q&A",
                "本文を変更",
            ]
        );
        assert_eq!(
            plan.payload("D_1"),
            json!({
                "query": UPDATE_MUTATION,
                "variables": {
                    "id": "D_1", "title": "New", "body": "changed", "categoryId": "DIC_1"
                }
            })
        );
    }

    #[test]
    fn plan_omits_unchanged_and_rejects_bad_input() {
        let only_body = Fields {
            body: "x".to_string(),
            ..base()
        };
        let payload = plan(&base(), &only_body, &categories())
            .unwrap()
            .payload("D_1");
        assert_eq!(payload["variables"], json!({ "id": "D_1", "body": "x" }));

        let empty_title = Fields {
            title: " ".to_string(),
            ..base()
        };
        assert!(plan(&base(), &empty_title, &categories()).is_err());
        let unknown = Fields {
            category: "Nope".to_string(),
            ..base()
        };
        assert!(plan(&base(), &unknown, &categories()).is_err());
    }

    #[test]
    fn comment_payload_and_url() {
        assert_eq!(
            comment_payload("D_1", "hi")["variables"],
            json!({ "id": "D_1", "body": "hi" })
        );
        let out = r#"{"data":{"addDiscussionComment":{"comment":{"url":"https://example.invalid/c/1"}}}}"#;
        assert_eq!(comment_url(out).unwrap(), "https://example.invalid/c/1");
        assert!(comment_url(r#"{"data":{}}"#).is_err());
        assert!(comment_url("oops").is_err());
    }
}
