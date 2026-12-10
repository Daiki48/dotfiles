//! IssueとPRの新規作成。`;hI`・`;hP`で、編集と同じfrontmatter形式の作成bufferを開き、
//! `:w`で内容を確認してから`gh {issue|pr} create`で作成する。リポジトリにテンプレートがあれば
//! 初期値に使い、複数あればファインダーで選ぶ。PRのheadは今のbranchで、pushしてあることを
//! 作成前に確かめる。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::finder::{self, Pick};
use crate::nvim::{self, Buffer, Result, Scope, call_function, echo, echo_err, set_option};

use super::super::comment::{Kind, confirm};
use super::super::github;
use super::template::{self, New, Template};
use super::{background, map_choose};

/// テンプレートを使わないときの選択肢。
const BLANK: &str = "（テンプレートなし）";

/// 開いている作成buffer。
struct Draft {
    kind: Kind,
    cwd: PathBuf,
    /// PRのhead branch。Issueでは空。
    head: String,
    /// 作成中。結果が届くまで`:w`を受け付けない。
    saving: bool,
}

thread_local! {
    static DRAFTS: RefCell<HashMap<i32, Draft>> = RefCell::new(HashMap::new());
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    /// 作成できたとき。作成したIssue・PRの詳細を開く。
    pub created: fn(Kind, u64),
}

fn buffer_name(kind: Kind) -> String {
    format!("harness://new/{}", kind.path())
}

/// 作成bufferを開くのに要るもの。
struct Prepared {
    head: String,
    base: String,
    templates: Vec<Template>,
}

/// `git`を実行し、標準出力の1行目（空のこともある）を返す。
fn git(cwd: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let output = github::run(cwd, "git", args)?;
    if !output.status.success() {
        return Err(github::first_line(&output.stderr));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().next().unwrap_or("").trim().to_string())
}

/// テンプレートと、PRならhead・baseを調べる。
fn prepare(cwd: &Path, kind: Kind) -> std::result::Result<Prepared, String> {
    let root = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let templates = template::templates(kind, Path::new(&root));
    if kind == Kind::Issue {
        return Ok(Prepared {
            head: String::new(),
            base: String::new(),
            templates,
        });
    }
    let head = git(cwd, &["branch", "--show-current"])
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or("branchを切り替えてから開いてください（detached HEADです）")?;
    let args: Vec<String> = [
        "repo",
        "view",
        "--json",
        "defaultBranchRef",
        "--jq",
        ".defaultBranchRef.name",
    ]
    .map(str::to_string)
    .to_vec();
    let base = github::gh(cwd, &args, None)?.trim().to_string();
    if head == base {
        return Err(format!(
            "今のbranchが既定のbranch（{base}）です。作業branchへ切り替えてから開いてください"
        ));
    }
    Ok(Prepared {
        head,
        base,
        templates,
    })
}

/// 作成bufferを新しいtabに開く。書きかけがあればそれを開く。
pub fn open(kind: Kind, cwd: PathBuf, hooks: Hooks) -> Result<()> {
    let existing = call_function::<i64>("bufnr", [buffer_name(kind).as_str().into()])?;
    if existing > 0 {
        let buf = Buffer::from(existing as i32);
        let modified = nvim::get_option::<bool>("modified", Scope::Buf(buf)).unwrap_or(false);
        if modified && DRAFTS.with_borrow(|d| d.contains_key(&buf.handle())) {
            nvim::exec("tab split")?;
            return buf.set_current();
        }
    }
    echo(&format!("Harness: {} の作成を準備中…", kind.name()));
    let dir = cwd.clone();
    background(
        move || prepare(&dir, kind),
        move |result| {
            let result = result.map_err(|err| format!("{} を作成できません: {err}", kind.name()));
            if let Err(err) = result.and_then(|prepared| {
                start(kind, cwd, prepared, hooks).map_err(|err| err.to_string())
            }) {
                echo_err(&format!("Harness: {err}"));
            }
        },
    );
    Ok(())
}

/// テンプレートが複数あれば選んでから、作成bufferを開く。
fn start(kind: Kind, cwd: PathBuf, prepared: Prepared, hooks: Hooks) -> Result<()> {
    let Prepared {
        head,
        base,
        mut templates,
    } = prepared;
    if templates.len() <= 1 {
        let new = templates.pop().map(|t| t.new).unwrap_or_default();
        return show(kind, cwd, head, New { base, ..new }, hooks);
    }
    let mut names: Vec<String> = templates.iter().map(|t| t.name.clone()).collect();
    names.push(BLANK.to_string());
    let collect = Box::new(move || Ok(names));
    finder::pick(
        "Template",
        collect,
        Pick::One(Box::new(move |name| {
            let new = templates
                .into_iter()
                .find(|t| t.name == name)
                .map(|t| t.new)
                .unwrap_or_default();
            if let Err(err) = show(kind, cwd, head, New { base, ..new }, hooks) {
                echo_err(&format!("Harness: 作成bufferを開けません: {err}"));
            }
        })),
    )
}

fn show(kind: Kind, cwd: PathBuf, head: String, new: New, hooks: Hooks) -> Result<()> {
    let name = buffer_name(kind);
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    if existing > 0 {
        nvim::exec(&format!("silent! bwipeout! {existing}"))?;
    }
    let buf = Buffer::create(false, false)?;
    buf.set_name(&name)?;
    let opts = Scope::Buf(buf);
    // `:w`を自前の作成処理で受ける。閉じても書きかけは残す。
    set_option("buftype", "acwrite", opts)?;
    set_option("bufhidden", "hide", opts)?;
    set_option("swapfile", false, opts)?;
    buf.set_lines(template::render(kind, &new))?;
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
    let target = if kind == Kind::Pr {
        format!("（{head} から）")
    } else {
        String::new()
    };
    DRAFTS.with_borrow_mut(|d| {
        d.insert(
            handle,
            Draft {
                kind,
                cwd,
                head,
                saving: false,
            },
        )
    });
    nvim::exec("tab split")?;
    buf.set_current()?;
    // タイトルの行の末尾へ移る。
    nvim::exec("call cursor(2, 1) | normal! $")?;
    echo(&format!(
        "Harness: 新しい{}{target}を書き、:w で作成します（作成前に確認します）。labels・assignees・milestoneの行は <CR> で選べます",
        kind.name()
    ));
    Ok(())
}

/// `:w`: 内容を確かめ、確認のうえ別スレッドで作成する。
fn save(handle: i32, hooks: Hooks) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((kind, cwd, head)) = DRAFTS.with_borrow(|d| {
        d.get(&handle)
            .filter(|d| !d.saving)
            .map(|d| (d.kind, d.cwd.clone(), d.head.clone()))
    }) else {
        echo("Harness: 作成中です");
        return Ok(());
    };
    let new = match template::parse(kind, &buf.lines()?) {
        Ok(new) if kind == Kind::Pr && new.base == head => {
            echo_err(&format!(
                "Harness: 作成しません: base が head と同じです（{head}）"
            ));
            return Ok(());
        }
        Ok(new) => new,
        Err(err) => {
            echo_err(&format!("Harness: 作成しません: {err}"));
            return Ok(());
        }
    };
    let summary = new.summary(kind, &head).join("\n");
    if !confirm(&format!("{} を作成しますか？\n\n{summary}", kind.name())) {
        echo("Harness: 作成を取りやめました（書いた内容は残しています）");
        return Ok(());
    }
    DRAFTS.with_borrow_mut(|d| {
        if let Some(draft) = d.get_mut(&handle) {
            draft.saving = true;
        }
    });
    echo(&format!("Harness: {} を作成中…", kind.name()));
    background(
        move || create(&cwd, kind, &head, &new),
        move |result| {
            DRAFTS.with_borrow_mut(|d| {
                if let Some(draft) = d.get_mut(&handle) {
                    draft.saving = false;
                }
            });
            match result {
                Ok(number) => {
                    if buf.is_valid() {
                        let _ = set_option("modified", false, Scope::Buf(buf));
                        let _ = nvim::exec(&format!("silent! bwipeout! {handle}"));
                    }
                    echo(&format!(
                        "Harness: {} #{number} を作成しました",
                        kind.name()
                    ));
                    (hooks.created)(kind, number);
                }
                Err(err) => echo_err(&format!(
                    "Harness: {} を作成できません（書いた内容は残しています）: {err}",
                    kind.name()
                )),
            }
        },
    );
    Ok(())
}

/// PRならheadがpush済みかを確かめてから作成し、番号を返す。
fn create(cwd: &Path, kind: Kind, head: &str, new: &New) -> std::result::Result<u64, String> {
    if kind == Kind::Pr {
        let upstream = format!("{head}@{{upstream}}");
        let remote = git(cwd, &["rev-parse", "--verify", "--quiet", &upstream]).map_err(|_| {
            format!("{head} をpushしてから作成してください（upstreamがありません）")
        })?;
        let local = git(cwd, &["rev-parse", "--verify", head])?;
        if remote != local {
            return Err(format!(
                "{head} とpush先が一致しません。pushしてから作成してください"
            ));
        }
    }
    let output = github::gh(cwd, &new.create_args(kind, head), Some(&new.body))?;
    template::created_number(kind, &output)
        .ok_or_else(|| format!("作成しましたが、番号を読み取れません: {}", output.trim()))
}
