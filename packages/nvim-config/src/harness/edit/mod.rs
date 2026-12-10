//! IssueとPRの編集。詳細tabの`e`で、frontmatter（タイトル・状態・ラベル・担当・マイルストーン）と
//! 本文のbufferを開き、`:w`で差分を確認してから反映する。frontmatterのラベル・担当・
//! マイルストーンの行では、`<CR>`でファインダーから選べる。
//! 取得と反映は別スレッドで行い、結果を`nvim::spawn`でメインスレッドへ戻す。

pub mod create;
pub mod discussion;
pub mod model;
pub mod review;
pub mod template;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::finder::{self, Pick};
use crate::nvim::{
    self, Buffer, Keymap, Result, Scope, Window, call_function, echo, echo_err, set_option,
};

use super::comment::{Kind, confirm};
use super::github;
use model::{Fields, Key};

/// 開いている編集buffer。
struct Draft {
    kind: Kind,
    number: u64,
    cwd: PathBuf,
    /// 開いたときの値。反映前に、GitHub側がこれから変わっていないかを確かめる。
    base: Fields,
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
    pub saved: fn(Kind, u64),
}

fn buffer_name(kind: Kind, number: u64) -> String {
    format!("harness://edit/{}/{number}", kind.path())
}

/// 別スレッドで`work`を実行し、結果をメインスレッドの`done`へ渡す。
fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let slot: Arc<Mutex<Option<T>>> = Arc::default();
    let filled = slot.clone();
    nvim::spawn(
        move || {
            let value = work();
            *filled.lock().unwrap_or_else(|p| p.into_inner()) = Some(value);
        },
        move || {
            let value = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(value) = value {
                done(value);
            }
        },
    );
}

/// 編集できる項目を取り直す。
fn fetch(cwd: &Path, kind: Kind, number: u64) -> std::result::Result<Fields, String> {
    let response: model::Response = github::graphql(
        cwd,
        model::FETCH_QUERY,
        &[
            ("owner", "{owner}".to_string()),
            ("name", "{repo}".to_string()),
            ("number", number.to_string()),
        ],
    )?;
    let node = response
        .data
        .repository
        .and_then(|r| r.issue_or_pull_request)
        .ok_or_else(|| format!("#{number} が見つかりません"))?;
    model::fields(kind, node)
}

/// 編集bufferを新しいtabに開く。書きかけがあればそれを開き、なければ取得してから開く。
pub fn open(kind: Kind, number: u64, cwd: PathBuf, hooks: Hooks) -> Result<()> {
    let name = buffer_name(kind, number);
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
    echo(&format!("Harness: {} #{number} を取得中…", kind.name()));
    let dir = cwd.clone();
    background(
        move || fetch(&dir, kind, number),
        move |result| match result {
            Ok(base) => {
                if let Err(err) = show(kind, number, cwd, base, hooks) {
                    echo_err(&format!("Harness: 編集bufferを開けません: {err}"));
                }
            }
            Err(err) => echo_err(&format!(
                "Harness: {} #{number} を取得できません: {err}",
                kind.name()
            )),
        },
    );
    Ok(())
}

fn show(kind: Kind, number: u64, cwd: PathBuf, base: Fields, hooks: Hooks) -> Result<()> {
    let name = buffer_name(kind, number);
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
    buf.set_lines(model::render(&base))?;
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
                kind,
                number,
                cwd,
                base,
                saving: false,
            },
        )
    });
    nvim::exec("tab split")?;
    buf.set_current()?;
    echo(&format!(
        "Harness: {} #{number} を編集し、:w で反映します（反映前に確認します）。labels・assignees・milestoneの行は <CR> で選べます",
        kind.name()
    ));
    Ok(())
}

/// frontmatterのbufferで`<CR>`を候補の選択にする。
fn map_choose(buf: Buffer, cwd: PathBuf) -> Result<()> {
    let handle = buf.handle();
    let keymap = Keymap::new().noremap().silent().nowait().callback(move || {
        if let Err(err) = choose(handle, cwd.clone()) {
            echo_err(&format!("Harness: {err}"));
        }
    });
    buf.set_keymap("n", "<CR>", "", &keymap)
}

/// `<CR>`: ラベル・担当・マイルストーン・カテゴリの行なら、候補から選ぶ。それ以外は通常の`<CR>`。
fn choose(handle: i32, cwd: PathBuf) -> Result<()> {
    let buf = Buffer::from(handle);
    let lines = buf.lines()?;
    let (line, _) = Window::current().cursor()?;
    let key = model::key_at(&lines, line.saturating_sub(1));
    let Some(key @ (Key::Labels | Key::Assignees | Key::Milestone | Key::Category)) = key else {
        return call_function("feedkeys", ["\r".into(), "n".into()]);
    };
    let current = lines[line - 1]
        .split_once(':')
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    let set = move |value: String| {
        if let Err(err) = replace_field(handle, key, &value) {
            echo_err(&format!("Harness: {err}"));
        }
    };
    let (title, args): (&str, Vec<&str>) = match key {
        Key::Labels => (
            "Labels",
            vec![
                "label", "list", "--limit", "1000", "--json", "name", "--jq", ".[].name",
            ],
        ),
        Key::Assignees => (
            "Assignees",
            vec![
                "api",
                "--paginate",
                "repos/{owner}/{repo}/assignees",
                "--jq",
                ".[].login",
            ],
        ),
        Key::Category => (
            "Category",
            vec![
                "api",
                "graphql",
                "-f",
                CATEGORY_QUERY,
                "-F",
                "owner={owner}",
                "-F",
                "name={repo}",
                "--jq",
                ".data.repository.discussionCategories.nodes[].name",
            ],
        ),
        _ => (
            "Milestone",
            vec![
                "api",
                "--paginate",
                "repos/{owner}/{repo}/milestones?state=open",
                "--jq",
                ".[].title",
            ],
        ),
    };
    let args: Vec<String> = args.into_iter().map(str::to_string).collect();
    let milestone = key == Key::Milestone;
    let single = milestone || key == Key::Category;
    let collect = Box::new(move || {
        let output = github::gh(&cwd, &args, None)?;
        let mut values: Vec<String> = output
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if milestone {
            // 「なし」を選べるようにする。
            values.insert(0, "-".to_string());
        }
        Ok(values)
    });
    let pick = if single {
        Pick::One(Box::new(move |value| {
            set(if value == "-" { String::new() } else { value })
        }))
    } else {
        Pick::Many {
            selected: model::list(&current),
            done: Box::new(move |values| set(model::join(&values))),
        }
    };
    finder::pick(title, collect, pick)
}

/// カテゴリの候補を取るquery（`-f`の値）。
const CATEGORY_QUERY: &str = "query=query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { discussionCategories(first: 100) { nodes { name } } } }";

/// frontmatterの`key`の行を書き換える。
fn replace_field(handle: i32, key: Key, value: &str) -> Result<()> {
    let buf = Buffer::from(handle);
    if !buf.is_valid() {
        return Ok(());
    }
    let lines = buf.lines()?;
    let Some(index) = (0..lines.len()).find(|&i| model::key_at(&lines, i) == Some(key)) else {
        return Ok(());
    };
    let line = format!("{}: {value}", key.name()).trim_end().to_string();
    nvim::api::<()>(
        "nvim_buf_set_lines",
        [
            buf.into(),
            (index as i64).into(),
            (index as i64 + 1).into(),
            true.into(),
            nvim::Value::List(vec![line.into()]),
        ],
    )
}

/// `:w`: 変更を確かめ、確認のうえ別スレッドで反映する。
fn save(handle: i32, hooks: Hooks) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((kind, number, cwd, base)) = DRAFTS.with_borrow(|d| {
        d.get(&handle)
            .filter(|d| !d.saving)
            .map(|d| (d.kind, d.number, d.cwd.clone(), d.base.clone()))
    }) else {
        echo("Harness: 反映中です");
        return Ok(());
    };
    let edited = match model::parse(&buf.lines()?) {
        Ok(edited) => edited,
        Err(err) => {
            echo_err(&format!("Harness: 反映しません: {err}"));
            return Ok(());
        }
    };
    let plan = match model::plan(&base, &edited) {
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
        "{} #{number} に次の変更を反映しますか？\n\n{summary}",
        kind.name()
    )) {
        echo("Harness: 反映を取りやめました（編集内容は残しています）");
        return Ok(());
    }
    DRAFTS.with_borrow_mut(|d| {
        if let Some(draft) = d.get_mut(&handle) {
            draft.saving = true;
        }
    });
    echo(&format!("Harness: {} #{number} に反映中…", kind.name()));
    background(
        move || apply(&cwd, kind, number, &base, &plan),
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
                    echo(&format!(
                        "Harness: {} #{number} に反映しました",
                        kind.name()
                    ));
                    (hooks.saved)(kind, number);
                }
                Err(err) => echo_err(&format!(
                    "Harness: {} #{number} に反映できません（編集内容は残しています）: {err}",
                    kind.name()
                )),
            }
        },
    );
    Ok(())
}

/// GitHub側が開いたときから変わっていないことを確かめ、項目を変えてから状態を変える。
fn apply(
    cwd: &Path,
    kind: Kind,
    number: u64,
    base: &Fields,
    plan: &model::Plan,
) -> std::result::Result<(), String> {
    let current = fetch(cwd, kind, number)?;
    if current != *base {
        return Err(
            "開いた後にGitHub側で変更されています。編集内容を控えてから :bwipeout! で閉じ、詳細tabの e で開き直してください"
                .to_string(),
        );
    }
    if let Some(args) = plan.edit_args(kind, number) {
        github::gh(cwd, &args, plan.body.as_deref())?;
    }
    if let Some(args) = plan.state_args(kind, number) {
        github::gh(cwd, &args, None)
            .map_err(|err| format!("状態以外は反映しましたが、状態を変えられません: {err}"))?;
    }
    Ok(())
}
