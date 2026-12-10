//! PR・Issue・Discussionへのコメント投稿。詳細tabの`c`で書くためのbufferを開き、`:w`で確認のうえ投稿する。
//! 投稿は別スレッドで行い、結果を`nvim::spawn`でメインスレッドへ戻す。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::nvim::{self, Buffer, Result, Scope, call_function, echo, echo_err, set_option};

use super::github;

/// コメントを付ける対象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pr,
    Issue,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Pr => "PR",
            Kind::Issue => "Issue",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Kind::Pr => "pr",
            Kind::Issue => "issue",
        }
    }
}

/// コメントを投稿する先。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Item(Kind),
    Discussion,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Target::Item(kind) => kind.name(),
            Target::Discussion => "Discussion",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Target::Item(kind) => kind.path(),
            Target::Discussion => "discussion",
        }
    }
}

/// 書きかけのコメント。
struct Draft {
    target: Target,
    number: u64,
    cwd: PathBuf,
    /// 投稿中。二重に投稿しないよう、結果が届くまで`:w`を受け付けない。
    posting: bool,
}

type Message = (i32, std::result::Result<String, String>);

struct Runtime {
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    hooks: Hooks,
}

thread_local! {
    /// bufferごとの書きかけのコメント。
    static DRAFTS: RefCell<HashMap<i32, Draft>> = RefCell::new(HashMap::new());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    /// 投稿できたとき。詳細を取り直して開き直す。
    pub posted: fn(Target, u64),
}

pub fn init(hooks: Hooks) -> Result<()> {
    if RUNTIME.with_borrow(Option::is_some) {
        return Ok(());
    }
    let (sender, receiver) = channel();
    RUNTIME.with_borrow_mut(|rt| {
        *rt = Some(Runtime {
            sender,
            receiver,
            hooks,
        })
    });
    Ok(())
}

fn exec(cmd: &str) -> Result<()> {
    nvim::exec(cmd)
}

/// 投稿する本文。末尾の空行と空白を除き、空なら`None`。
pub fn normalize(lines: &[String]) -> Option<String> {
    let body = lines.join("\n");
    let body = body.trim_end();
    (!body.trim().is_empty()).then(|| body.to_string())
}

/// コメントを書くbufferを新しいtabに開く。同じ対象の書きかけがあれば、それを開く。
pub fn open(target: Target, number: u64, cwd: PathBuf) -> Result<()> {
    let name = format!("harness://comment/{}/{number}", target.path());
    let existing = call_function::<i64>("bufnr", [name.as_str().into()])?;
    let buf = if existing > 0 {
        Buffer::from(existing as i32)
    } else {
        let buf = Buffer::create(false, false)?;
        buf.set_name(&name)?;
        let opts = Scope::Buf(buf);
        // `:w`を自前の投稿処理で受ける。閉じても書きかけは残す。
        set_option("buftype", "acwrite", opts)?;
        set_option("bufhidden", "hide", opts)?;
        set_option("swapfile", false, opts)?;
        set_option("filetype", "markdown", opts)?;
        exec(&format!(
            "autocmd BufWriteCmd <buffer={handle}> lua require('nvim_config').harness_post_comment({handle})",
            handle = buf.handle()
        ))?;
        DRAFTS.with_borrow_mut(|drafts| {
            drafts.insert(
                buf.handle(),
                Draft {
                    target,
                    number,
                    cwd,
                    posting: false,
                },
            )
        });
        buf
    };
    exec("tab split")?;
    buf.set_current()?;
    echo(&format!(
        "Harness: {} #{number} へのコメントを書き、:w で投稿します（投稿前に確認します）",
        target.name()
    ));
    Ok(())
}

/// 確認のダイアログ。`vim.fn.confirm`を経由し、「はい」なら`true`。既定は「いいえ」。
pub fn confirm(message: &str) -> bool {
    call_function::<i64>(
        "luaeval",
        ["vim.fn.confirm(_A, '&Yes\\n&No', 2)".into(), message.into()],
    )
    .is_ok_and(|choice| choice == 1)
}

/// `:w`で呼ばれる。本文を確かめ、確認のうえ別スレッドで投稿する。
pub fn post(handle: i32) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((target, number, cwd)) = DRAFTS.with_borrow(|drafts| {
        drafts
            .get(&handle)
            .filter(|d| !d.posting)
            .map(|d| (d.target, d.number, d.cwd.clone()))
    }) else {
        echo("Harness: 投稿中です");
        return Ok(());
    };
    let lines = buf.lines()?;
    let Some(body) = normalize(&lines) else {
        echo_err("Harness: 本文が空のため投稿しません");
        return Ok(());
    };
    if !confirm(&format!(
        "{} #{number} にコメントを投稿しますか？",
        target.name()
    )) {
        echo("Harness: 投稿を取りやめました（書きかけは残しています）");
        return Ok(());
    }
    let Some((sender, hooks)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.hooks)))
    else {
        return Ok(());
    };
    DRAFTS.with_borrow_mut(|drafts| {
        if let Some(draft) = drafts.get_mut(&handle) {
            draft.posting = true;
        }
    });
    echo(&format!("Harness: {} #{number} に投稿中…", target.name()));
    nvim::spawn(
        move || {
            let result = match target {
                Target::Item(_) => github::post_comment(&cwd, number, &body),
                Target::Discussion => super::edit::discussion::post_comment(&cwd, number, &body),
            };
            let _ = sender.send((handle, result));
        },
        move || drain(hooks),
    );
    Ok(())
}

fn drain(hooks: Hooks) {
    let messages: Vec<Message> = RUNTIME.with_borrow(|rt| {
        rt.as_ref()
            .map(|rt| rt.receiver.try_iter().collect())
            .unwrap_or_default()
    });
    for (handle, result) in messages {
        let Some((target, number)) = DRAFTS.with_borrow_mut(|drafts| match &result {
            Ok(_) => drafts.remove(&handle).map(|d| (d.target, d.number)),
            Err(_) => drafts.get_mut(&handle).map(|d| {
                d.posting = false;
                (d.target, d.number)
            }),
        }) else {
            continue;
        };
        match result {
            Ok(url) => {
                let buf = Buffer::from(handle);
                if buf.is_valid() {
                    let _ = set_option("modified", false, Scope::Buf(buf));
                    let _ = exec(&format!("silent! bwipeout! {handle}"));
                }
                echo(&format!(
                    "Harness: {} #{number} に投稿しました {url}",
                    target.name()
                ));
                (hooks.posted)(target, number);
            }
            Err(err) => echo_err(&format!(
                "Harness: {} #{number} に投稿できません（書きかけは残しています）: {err}",
                target.name()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn normalize_trims_trailing_blank_lines_and_rejects_empty() {
        assert_eq!(
            normalize(&lines(&["LGTM", "", "  - nit  ", "", ""])),
            Some("LGTM\n\n  - nit".to_string())
        );
        assert_eq!(normalize(&lines(&["", "   ", ""])), None);
        assert_eq!(normalize(&[]), None);
        // 先頭の字下げはmarkdownの意味を持つため残す。
        assert_eq!(
            normalize(&lines(&["    code"])),
            Some("    code".to_string())
        );
    }
}
