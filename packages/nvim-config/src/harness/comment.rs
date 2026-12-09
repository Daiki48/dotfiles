//! PRとIssueへのコメント投稿。詳細tabの`c`で書くためのbufferを開き、`:w`で確認のうえ投稿する。
//! 投稿は別スレッドで行い、結果をlibuvのAsyncHandleでメインスレッドへ戻す。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use nvim_oxi::Result;
use nvim_oxi::api::opts::{ExecOpts, OptionOpts};
use nvim_oxi::api::{self, Buffer};
use nvim_oxi::libuv::AsyncHandle;

use super::github;

/// コメントを付ける対象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pr,
    Issue,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Pr => "PR",
            Kind::Issue => "Issue",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Kind::Pr => "pr",
            Kind::Issue => "issue",
        }
    }
}

/// 書きかけのコメント。
struct Draft {
    kind: Kind,
    number: u64,
    cwd: PathBuf,
    /// 投稿中。二重に投稿しないよう、結果が届くまで`:w`を受け付けない。
    posting: bool,
}

type Message = (i32, std::result::Result<String, String>);

struct Runtime {
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    wake: AsyncHandle,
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
    pub posted: fn(Kind, u64),
}

pub fn init(hooks: Hooks) -> Result<()> {
    if RUNTIME.with_borrow(Option::is_some) {
        return Ok(());
    }
    let (sender, receiver) = channel();
    let wake = AsyncHandle::new(move || {
        nvim_oxi::schedule(move |_| {
            drain(hooks);
            Ok::<_, nvim_oxi::Error>(())
        });
        Ok::<_, nvim_oxi::Error>(())
    })?;
    RUNTIME.with_borrow_mut(|rt| {
        *rt = Some(Runtime {
            sender,
            receiver,
            wake,
        })
    });
    Ok(())
}

fn exec(cmd: &str) -> Result<()> {
    api::exec2(cmd, &ExecOpts::builder().build())?;
    Ok(())
}

/// 投稿する本文。末尾の空行と空白を除き、空なら`None`。
pub fn normalize(lines: &[String]) -> Option<String> {
    let body = lines.join("\n");
    let body = body.trim_end();
    (!body.trim().is_empty()).then(|| body.to_string())
}

/// コメントを書くbufferを新しいtabに開く。同じ対象の書きかけがあれば、それを開く。
pub fn open(kind: Kind, number: u64, cwd: PathBuf) -> Result<()> {
    let name = format!("harness://comment/{}/{number}", kind.path());
    let existing = api::call_function::<_, i64>("bufnr", (name.as_str(),))?;
    let buf = if existing > 0 {
        Buffer::from(existing as i32)
    } else {
        let mut buf = api::create_buf(false, false)?;
        buf.set_name(&name)?;
        let opts = OptionOpts::builder().buffer(buf.clone()).build();
        // `:w`を自前の投稿処理で受ける。閉じても書きかけは残す。
        api::set_option_value("buftype", "acwrite", &opts)?;
        api::set_option_value("bufhidden", "hide", &opts)?;
        api::set_option_value("swapfile", false, &opts)?;
        api::set_option_value("filetype", "markdown", &opts)?;
        // nvim-oxiの`create_autocmd`はNeovim 0.12と構造体が合わないため、Vimscriptで登録する。
        exec(&format!(
            "autocmd BufWriteCmd <buffer={handle}> lua require('nvim_config').harness_post_comment({handle})",
            handle = buf.handle()
        ))?;
        DRAFTS.with_borrow_mut(|drafts| {
            drafts.insert(
                buf.handle(),
                Draft {
                    kind,
                    number,
                    cwd,
                    posting: false,
                },
            )
        });
        buf
    };
    exec("tab split")?;
    api::set_current_buf(&buf)?;
    api::out_write(format!(
        "Harness: {} #{number} へのコメントを書き、:w で投稿します（投稿前に確認します）\n",
        kind.name()
    ));
    Ok(())
}

/// 確認のダイアログ。`vim.fn.confirm`を経由し、「はい」なら`true`。既定は「いいえ」。
fn confirm(message: &str) -> bool {
    api::call_function::<_, i64>(
        "luaeval",
        (
            "vim.fn.confirm(_A, '&Yes\\n&No', 2)",
            nvim_oxi::Object::from(message),
        ),
    )
    .is_ok_and(|choice| choice == 1)
}

/// `:w`で呼ばれる。本文を確かめ、確認のうえ別スレッドで投稿する。
pub fn post(handle: i32) -> Result<()> {
    let buf = Buffer::from(handle);
    let Some((kind, number, cwd)) = DRAFTS.with_borrow(|drafts| {
        drafts
            .get(&handle)
            .filter(|d| !d.posting)
            .map(|d| (d.kind, d.number, d.cwd.clone()))
    }) else {
        api::out_write("Harness: 投稿中です\n");
        return Ok(());
    };
    let lines: Vec<String> = buf
        .get_lines(.., false)?
        .map(|line| line.to_string_lossy().into_owned())
        .collect();
    let Some(body) = normalize(&lines) else {
        api::err_writeln("Harness: 本文が空のため投稿しません");
        return Ok(());
    };
    if !confirm(&format!(
        "{} #{number} にコメントを投稿しますか？",
        kind.name()
    )) {
        api::out_write("Harness: 投稿を取りやめました（書きかけは残しています）\n");
        return Ok(());
    }
    let Some((sender, wake)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.wake.clone())))
    else {
        return Ok(());
    };
    DRAFTS.with_borrow_mut(|drafts| {
        if let Some(draft) = drafts.get_mut(&handle) {
            draft.posting = true;
        }
    });
    api::out_write(format!("Harness: {} #{number} に投稿中…\n", kind.name()));
    std::thread::spawn(move || {
        let _ = sender.send((handle, github::post_comment(&cwd, number, &body)));
        let _ = wake.send();
    });
    Ok(())
}

fn drain(hooks: Hooks) {
    let messages: Vec<Message> = RUNTIME.with_borrow(|rt| {
        rt.as_ref()
            .map(|rt| rt.receiver.try_iter().collect())
            .unwrap_or_default()
    });
    for (handle, result) in messages {
        let Some((kind, number)) = DRAFTS.with_borrow_mut(|drafts| match &result {
            Ok(_) => drafts.remove(&handle).map(|d| (d.kind, d.number)),
            Err(_) => drafts.get_mut(&handle).map(|d| {
                d.posting = false;
                (d.kind, d.number)
            }),
        }) else {
            continue;
        };
        match result {
            Ok(url) => {
                let buf = Buffer::from(handle);
                if buf.is_valid() {
                    let opts = OptionOpts::builder().buffer(buf.clone()).build();
                    let _ = api::set_option_value("modified", false, &opts);
                    let _ = exec(&format!("silent! bwipeout! {handle}"));
                }
                api::out_write(format!(
                    "Harness: {} #{number} に投稿しました {url}\n",
                    kind.name()
                ));
                (hooks.posted)(kind, number);
            }
            Err(err) => api::err_writeln(&format!(
                "Harness: {} #{number} に投稿できません（書きかけは残しています）: {err}",
                kind.name()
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
