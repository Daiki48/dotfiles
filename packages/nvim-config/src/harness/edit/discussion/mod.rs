//! Discussionの編集。詳細tabの`e`で、frontmatter（タイトル・カテゴリ）と本文のbufferを開き、
//! `:w`で差分を確認してからGraphQLのmutationで反映する。categoryの行は`<CR>`で選べる。
//! コメントの投稿（詳細tabの`c`）で使う、node IDの取得とmutationもここに置く。

pub mod model;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::nvim::{self, Buffer, Result, Scope, call_function, echo, echo_err, set_option};

use super::super::comment::confirm;
use super::super::github;
use super::{background, map_choose};
use model::{Category, Fetched, Fields};

/// 開いている編集buffer。
struct Draft {
    number: u64,
    cwd: PathBuf,
    id: String,
    /// 開いたときの値。反映前に、GitHub側がこれから変わっていないかを確かめる。
    base: Fields,
    categories: Vec<Category>,
    /// 反映中。結果が届くまで`:w`を受け付けない。
    saving: bool,
}

thread_local! {
    static DRAFTS: RefCell<HashMap<i32, Draft>> = RefCell::new(HashMap::new());
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    /// 反映できたとき。詳細を取り直して開き直す。
    pub saved: fn(u64),
}

fn buffer_name(number: u64) -> String {
    format!("harness://edit/discussion/{number}")
}

/// 編集できる項目とカテゴリの一覧を取り直す。
fn fetch(cwd: &Path, number: u64) -> std::result::Result<Fetched, String> {
    let response: model::Response = github::graphql(
        cwd,
        model::FETCH_QUERY,
        &[
            ("owner", "{owner}".to_string()),
            ("name", "{repo}".to_string()),
            ("number", number.to_string()),
        ],
    )?;
    model::fetched(number, response)
}

/// `payload`を`gh api graphql`へstdinで渡す。
fn mutate(cwd: &Path, payload: &serde_json::Value) -> std::result::Result<String, String> {
    let args: Vec<String> = ["api", "graphql", "--input", "-"]
        .map(str::to_string)
        .to_vec();
    github::gh(cwd, &args, Some(&payload.to_string()))
}

/// Discussionにコメントを投稿し、投稿したコメントのURLを返す。別スレッドから呼ぶ。
pub fn post_comment(cwd: &Path, number: u64, body: &str) -> std::result::Result<String, String> {
    let fetched = fetch(cwd, number)?;
    let output = mutate(cwd, &model::comment_payload(&fetched.id, body))?;
    model::comment_url(&output)
}

/// 編集bufferを新しいtabに開く。書きかけがあればそれを開き、なければ取得してから開く。
pub fn open(number: u64, cwd: PathBuf, hooks: Hooks) -> Result<()> {
    let name = buffer_name(number);
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    if existing > 0 {
        let buf = Buffer::from(existing as i32);
        let modified = nvim::get_option::<bool>("modified", Scope::Buf(buf)).unwrap_or(false);
        // 書きかけなら開くだけにする。変更がなければ取り直す。
        if modified && DRAFTS.with_borrow(|d| d.contains_key(&buf.handle())) {
            nvim::exec("tab split")?;
            return buf.set_current();
        }
    }
    echo(&format!("Harness: Discussion #{number} を取得中…"));
    let dir = cwd.clone();
    background(
        move || fetch(&dir, number),
        move |result| match result {
            Ok(fetched) => {
                if let Err(err) = show(number, cwd, fetched, hooks) {
                    echo_err(&format!("Harness: 編集bufferを開けません: {err}"));
                }
            }
            Err(err) => echo_err(&format!(
                "Harness: Discussion #{number} を取得できません: {err}"
            )),
        },
    );
    Ok(())
}

fn show(number: u64, cwd: PathBuf, fetched: Fetched, hooks: Hooks) -> Result<()> {
    let name = buffer_name(number);
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    if existing > 0 {
        nvim::exec(&format!("silent! bwipeout! {existing}"))?;
    }
    let buf = Buffer::create(false, false)?;
    buf.set_name(&name)?;
    let opts = Scope::Buf(buf);
    // `:w`を自前の反映処理で受ける。閉じても書きかけは残す。
    set_option("buftype", "acwrite", opts)?;
    set_option("bufhidden", "hide", opts)?;
    set_option("swapfile", false, opts)?;
    buf.set_lines(model::render(&fetched.fields))?;
    set_option("modified", false, opts)?;
    set_option("filetype", "markdown", opts)?;
    let handle = buf.handle();
    buf.on(&["BufWriteCmd"], move || {
        if let Err(err) = save(handle, hooks) {
            echo_err(&format!("Harness: {err}"));
        }
    })?;
    buf.on(&["BufWipeout"], move || {
        DRAFTS.with_borrow_mut(|d| d.remove(&handle));
    })?;
    map_choose(buf, cwd.clone())?;
    DRAFTS.with_borrow_mut(|d| {
        d.insert(
            handle,
            Draft {
                number,
                cwd,
                id: fetched.id,
                base: fetched.fields,
                categories: fetched.categories,
                saving: false,
            },
        )
    });
    nvim::exec("tab split")?;
    buf.set_current()?;
    echo(&format!(
        "Harness: Discussion #{number} を編集し、:w で反映します（反映前に確認します）。categoryの行は <CR> で選べます"
    ));
    Ok(())
}

/// `:w`: 変更を確かめ、確認のうえ別スレッドで反映する。
fn save(handle: i32, hooks: Hooks) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((number, cwd, id, base, categories)) = DRAFTS.with_borrow(|d| {
        d.get(&handle).filter(|d| !d.saving).map(|d| {
            (
                d.number,
                d.cwd.clone(),
                d.id.clone(),
                d.base.clone(),
                d.categories.clone(),
            )
        })
    }) else {
        echo("Harness: 反映中です");
        return Ok(());
    };
    let plan = match model::parse(&buf.lines()?)
        .and_then(|edited| model::plan(&base, &edited, &categories))
    {
        Ok(plan) => plan,
        Err(err) => {
            echo_err(&format!("Harness: 反映しません: {err}"));
            return Ok(());
        }
    };
    if plan.is_empty() {
        set_option("modified", false, Scope::Buf(buf))?;
        echo("Harness: 変更はありません");
        return Ok(());
    }
    let summary = plan.summary(&base).join("\n");
    if !confirm(&format!(
        "Discussion #{number} に次の変更を反映しますか？\n\n{summary}"
    )) {
        echo("Harness: 反映を取りやめました（編集内容は残しています）");
        return Ok(());
    }
    DRAFTS.with_borrow_mut(|d| {
        if let Some(draft) = d.get_mut(&handle) {
            draft.saving = true;
        }
    });
    echo(&format!("Harness: Discussion #{number} に反映中…"));
    background(
        move || apply(&cwd, number, &id, &base, &plan),
        move |result| {
            DRAFTS.with_borrow_mut(|d| {
                if let Some(draft) = d.get_mut(&handle) {
                    draft.saving = false;
                }
            });
            match result {
                Ok(()) => {
                    if buf.is_valid() {
                        let _ = set_option("modified", false, Scope::Buf(buf));
                        let _ = nvim::exec(&format!("silent! bwipeout! {handle}"));
                    }
                    echo(&format!("Harness: Discussion #{number} に反映しました"));
                    (hooks.saved)(number);
                }
                Err(err) => echo_err(&format!(
                    "Harness: Discussion #{number} に反映できません（編集内容は残しています）: {err}"
                )),
            }
        },
    );
    Ok(())
}

/// GitHub側が開いたときから変わっていないことを確かめてから反映する。
fn apply(
    cwd: &Path,
    number: u64,
    id: &str,
    base: &Fields,
    plan: &model::Plan,
) -> std::result::Result<(), String> {
    let current = fetch(cwd, number)?;
    if current.id != id || current.fields != *base {
        return Err(
            "開いた後にGitHub側で変更されています。編集内容を控えてから :bwipeout! で閉じ、詳細tabの e で開き直してください"
                .to_string(),
        );
    }
    mutate(cwd, &plan.payload(id)).map(|_| ())
}
