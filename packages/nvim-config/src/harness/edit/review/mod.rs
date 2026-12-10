//! PRのreview。PRのdiff（左右に並べたbase・head）の`c`で行コメントを書き、`:w`で下書きに溜める
//! （visual modeの`c`は選んだ範囲へのコメント）。PR詳細tabの`r`でreview用bufferを開き、
//! event（comment・approve・request_changes）と本文を書いて`:w`で確認のうえ、下書きの
//! 行コメントとまとめて1回で送る。下書きはNeovimの中だけにあり、終了すると消える。

pub mod model;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::nvim::{
    self, Buffer, Keymap, Result, Scope, Window, call_function, echo, echo_err, set_option,
};

use super::super::comment::{confirm, normalize};
use super::super::github;
use super::background;
use model::{Event, LineComment, Review, Side};

/// PRごとの下書きの行コメント。
#[derive(Default)]
struct Pending {
    /// 行コメントを付けるcommit（diffを作ったときのhead）。
    commit: String,
    comments: Vec<LineComment>,
}

/// 書いている途中の行コメント。
struct Writing {
    number: u64,
    commit: String,
    comment: LineComment,
}

/// 開いているreview用buffer。
struct Draft {
    number: u64,
    cwd: PathBuf,
    /// 開いたときに並べた下書きの件数。これより増えていれば、bufferに無い下書きがある。
    rendered: usize,
    /// 送信中。結果が届くまで`:w`を受け付けない。
    saving: bool,
}

thread_local! {
    static PENDING: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
    static WRITING: RefCell<HashMap<i32, Writing>> = RefCell::new(HashMap::new());
    static DRAFTS: RefCell<HashMap<i32, Draft>> = RefCell::new(HashMap::new());
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    /// 送信できたとき。詳細を取り直して開き直す。
    pub submitted: fn(u64),
}

/// `:w`を自前の処理で受けるbufferを作る。閉じても書きかけは残す。
fn writable(name: &str) -> Result<Buffer> {
    let buf = Buffer::create(false, false)?;
    buf.set_name(name)?;
    let opts = Scope::Buf(buf);
    set_option("buftype", "acwrite", opts)?;
    set_option("bufhidden", "hide", opts)?;
    set_option("swapfile", false, opts)?;
    set_option("filetype", "markdown", opts)?;
    Ok(buf)
}

/// diffのpaneで、`c`を行コメントにする。`path`はPRの変更後のpath、`commit`はhead。
pub fn map_pane(buf: Buffer, number: u64, path: String, side: Side, commit: String) -> Result<()> {
    let (normal_path, normal_commit) = (path.clone(), commit.clone());
    let keymap = Keymap::new().noremap().silent().nowait().callback(move || {
        let result = Window::current().cursor().and_then(|(line, _)| {
            open_comment(
                number,
                normal_path.clone(),
                side,
                model::span(line as u64, line as u64),
                normal_commit.clone(),
            )
        });
        if let Err(err) = result {
            echo_err(&format!("Harness: {err}"));
        }
    });
    buf.set_keymap("n", "c", "", &keymap)?;
    let keymap = Keymap::new().noremap().silent().nowait().callback(move || {
        let result = (|| {
            let first = call_function::<i64>("line", ["v".into()])?;
            let last = call_function::<i64>("line", [".".into()])?;
            // visual modeを抜けてから開く。
            call_function::<i64>("feedkeys", ["\x1b".into(), "nx".into()])?;
            open_comment(
                number,
                path.clone(),
                side,
                model::span(first.max(1) as u64, last.max(1) as u64),
                commit.clone(),
            )
        })();
        if let Err(err) = result {
            echo_err(&format!("Harness: {err}"));
        }
    });
    buf.set_keymap("x", "c", "", &keymap)
}

/// 行コメントを書くbufferを新しいtabに開く。同じ位置の書きかけがあれば、それを開く。
fn open_comment(
    number: u64,
    path: String,
    side: Side,
    (start, line): (Option<u64>, u64),
    commit: String,
) -> Result<()> {
    let comment = LineComment {
        path,
        side,
        start,
        line,
        body: String::new(),
    };
    let name = format!(
        "harness://review/{number}/{}/{}:{}",
        side.label(),
        comment.path,
        comment.range()
    );
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    let buf = if existing > 0 && WRITING.with_borrow(|w| w.contains_key(&(existing as i32))) {
        Buffer::from(existing as i32)
    } else {
        if existing > 0 {
            nvim::exec(&format!("silent! bwipeout! {existing}"))?;
        }
        let buf = writable(&name)?;
        let handle = buf.handle();
        buf.on(&["BufWriteCmd"], move || {
            if let Err(err) = add_comment(handle) {
                echo_err(&format!("Harness: {err}"));
            }
        })?;
        buf.on(&["BufWipeout"], move || {
            WRITING.with_borrow_mut(|w| w.remove(&handle));
        })?;
        WRITING.with_borrow_mut(|w| {
            w.insert(
                handle,
                Writing {
                    number,
                    commit,
                    comment: comment.clone(),
                },
            )
        });
        buf
    };
    nvim::exec("tab split")?;
    buf.set_current()?;
    echo(&format!(
        "Harness: PR #{number} の {} への行コメントを書き、:w で下書きに追加します（PR詳細の r でまとめて送ります）",
        comment.location()
    ));
    Ok(())
}

/// 行コメントの`:w`: 下書きに加える。送るのはPR詳細の`r`から。
fn add_comment(handle: i32) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some(body) = normalize(&buf.lines()?) else {
        echo_err("Harness: 本文が空のため下書きに加えません");
        return Ok(());
    };
    let Some((number, commit, comment)) = WRITING.with_borrow(|w| {
        w.get(&handle)
            .map(|w| (w.number, w.commit.clone(), w.comment.clone()))
    }) else {
        return Ok(());
    };
    let added = PENDING.with_borrow_mut(|p| {
        let pending = p.entry(number).or_default();
        if !pending.comments.is_empty() && pending.commit != commit {
            return Err(
                "下書きの行コメントは別のcommit（以前のhead）に対するものです。先に PR詳細の r で送るか、review用bufferで消してください"
                    .to_string(),
            );
        }
        pending.commit = commit;
        pending.comments.push(LineComment { body, ..comment.clone() });
        Ok(pending.comments.len())
    });
    match added {
        Ok(count) => {
            set_option("modified", false, Scope::Buf(buf))?;
            nvim::exec(&format!("silent! bwipeout! {handle}"))?;
            echo(&format!(
                "Harness: {} への行コメントを下書きに加えました（PR #{number} の下書き {count}件。PR詳細の r で送ります）",
                comment.location()
            ));
        }
        Err(err) => echo_err(&format!("Harness: {err}")),
    }
    Ok(())
}

fn review_name(number: u64) -> String {
    format!("harness://review/{number}")
}

/// PR詳細の`r`: review用bufferを新しいtabに開く。書きかけがあればそれを開き、なければ
/// 下書きの行コメントを並べて開く。
pub fn open(number: u64, cwd: PathBuf, hooks: Hooks) -> Result<()> {
    let name = review_name(number);
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    if existing > 0 {
        let buf = Buffer::from(existing as i32);
        let modified = nvim::get_option::<bool>("modified", Scope::Buf(buf)).unwrap_or(false);
        if modified && DRAFTS.with_borrow(|d| d.contains_key(&buf.handle())) {
            nvim::exec("tab split")?;
            buf.set_current()?;
            echo(
                "Harness: 書きかけのreviewを開きました。後から加えた行コメントは、:bwipeout! で閉じて r で開き直すと並びます",
            );
            return Ok(());
        }
        nvim::exec(&format!("silent! bwipeout! {existing}"))?;
    }
    let comments = PENDING.with_borrow(|p| {
        p.get(&number)
            .map(|p| p.comments.clone())
            .unwrap_or_default()
    });
    let rendered = comments.len();
    let buf = writable(&name)?;
    buf.set_lines(model::render(&Review {
        event: Event::Comment,
        body: String::new(),
        comments,
    }))?;
    set_option("modified", false, Scope::Buf(buf))?;
    let handle = buf.handle();
    buf.on(&["BufWriteCmd"], move || {
        if let Err(err) = submit(handle, hooks) {
            echo_err(&format!("Harness: {err}"));
        }
    })?;
    buf.on(&["BufWipeout"], move || {
        DRAFTS.with_borrow_mut(|d| d.remove(&handle));
    })?;
    DRAFTS.with_borrow_mut(|d| {
        d.insert(
            handle,
            Draft {
                number,
                cwd,
                rendered,
                saving: false,
            },
        )
    });
    nvim::exec("tab split")?;
    buf.set_current()?;
    echo(&format!(
        "Harness: PR #{number} のreviewを書き、:w で送ります（送る前に確認します）。eventは comment・approve・request_changes。行コメントは区切りの行ごと消すと送りません"
    ));
    Ok(())
}

/// review用bufferの`:w`: 確かめ、確認のうえ別スレッドで送る。
fn submit(handle: i32, hooks: Hooks) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((number, cwd, rendered)) = DRAFTS.with_borrow(|d| {
        d.get(&handle)
            .filter(|d| !d.saving)
            .map(|d| (d.number, d.cwd.clone(), d.rendered))
    }) else {
        echo("Harness: 送信中です");
        return Ok(());
    };
    let review = match model::parse(&buf.lines()?) {
        Ok(review) => review,
        Err(err) => {
            echo_err(&format!("Harness: 送りません: {err}"));
            return Ok(());
        }
    };
    // 開いた後に加えた下書きを黙って捨てないよう、bufferに無い下書きがあれば止める。
    let (commit, pending) = PENDING.with_borrow(|p| {
        p.get(&number)
            .map(|p| (p.commit.clone(), p.comments.len()))
            .unwrap_or_default()
    });
    if pending > rendered {
        echo_err(
            "Harness: 送りません: review用bufferを開いた後に行コメントが加わっています。内容を控えてから :bwipeout! で閉じ、r で開き直してください",
        );
        return Ok(());
    }
    let summary = review.summary().join("\n");
    if !confirm(&format!("PR #{number} にreviewを送りますか？\n\n{summary}")) {
        echo("Harness: 送信を取りやめました（書いた内容は残しています）");
        return Ok(());
    }
    DRAFTS.with_borrow_mut(|d| {
        if let Some(draft) = d.get_mut(&handle) {
            draft.saving = true;
        }
    });
    echo(&format!("Harness: PR #{number} にreviewを送信中…"));
    background(
        move || send(&cwd, number, &commit, &review),
        move |result| {
            DRAFTS.with_borrow_mut(|d| {
                if let Some(draft) = d.get_mut(&handle) {
                    draft.saving = false;
                }
            });
            match result {
                Ok(()) => {
                    // 送った時点までの下書きを消す。送信中に加えたものは残す。
                    PENDING.with_borrow_mut(|p| {
                        if let Some(entry) = p.get_mut(&number) {
                            entry.comments.drain(..pending.min(entry.comments.len()));
                            if entry.comments.is_empty() {
                                p.remove(&number);
                            }
                        }
                    });
                    if buf.is_valid() {
                        let _ = set_option("modified", false, Scope::Buf(buf));
                        let _ = nvim::exec(&format!("silent! bwipeout! {handle}"));
                    }
                    echo(&format!("Harness: PR #{number} にreviewを送りました"));
                    (hooks.submitted)(number);
                }
                Err(err) => echo_err(&format!(
                    "Harness: PR #{number} にreviewを送れません（書いた内容は残しています）: {err}"
                )),
            }
        },
    );
    Ok(())
}

/// 今のheadを確かめてから送る。行コメントは、作ったときのheadから変わっていれば送らない。
fn send(cwd: &Path, number: u64, commit: &str, review: &Review) -> std::result::Result<(), String> {
    let args: Vec<String> = [
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "headRefOid",
        "--jq",
        ".headRefOid",
    ]
    .map(str::to_string)
    .to_vec();
    let head = github::gh(cwd, &args, None)?.trim().to_string();
    if head.is_empty() {
        return Err("PRのheadを取得できません".to_string());
    }
    if !review.comments.is_empty() && commit != head {
        return Err(
            "行コメントを書いた後にPRのheadが更新されています。行番号がずれるため送りません。r のbufferで行コメントを消して送るか、diffを開き直して書き直してください"
                .to_string(),
        );
    }
    let path = format!("repos/{{owner}}/{{repo}}/pulls/{number}/reviews");
    let args: Vec<String> = ["api", "-X", "POST", &path, "--input", "-"]
        .map(str::to_string)
        .to_vec();
    github::gh(cwd, &args, Some(&review.payload(&head).to_string())).map(|_| ())
}
