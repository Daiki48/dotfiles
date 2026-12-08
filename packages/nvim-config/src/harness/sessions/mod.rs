//! Sessions欄とwinbarの状態管理。各エージェントの保存ファイルと`/proc`を読むだけで、APIは使わない。
//! ハーネスかエージェントのterminalが表示されている間だけ、5秒ごとに別スレッドで取り直す。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use model::Row;
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::now;

/// 自動更新の間隔（秒）。
const REFRESH_SECONDS: i64 = 5;

#[derive(Default)]
struct Sessions {
    cwd: PathBuf,
    all: bool,
    rows: Option<Vec<Row>>,
    inflight: bool,
    updated_at: Option<i64>,
}

type Message = (PathBuf, bool, Vec<Row>);

struct Runtime {
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    wake: AsyncHandle,
    _timer: TimerHandle,
}

thread_local! {
    static SESSIONS: RefCell<Sessions> = RefCell::new(Sessions::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
pub struct Hooks {
    /// 更新が必要か（ハーネスかエージェントのterminalが見えているか）。
    pub active: fn() -> bool,
    pub redraw: fn(),
    pub cwd: fn() -> Option<PathBuf>,
}

pub fn init(hooks: Hooks) -> nvim_oxi::Result<()> {
    if RUNTIME.with_borrow(Option::is_some) {
        return Ok(());
    }
    let (sender, receiver) = channel();
    // libuvのcallbackからはNeovim APIを直接呼ばず、次のevent loopで処理する。
    let wake = AsyncHandle::new(move || {
        nvim_oxi::schedule(move |_| {
            drain(hooks);
            Ok::<_, nvim_oxi::Error>(())
        });
        Ok::<_, nvim_oxi::Error>(())
    })?;
    let timer = TimerHandle::start(Duration::from_secs(1), Duration::from_secs(1), move |_| {
        nvim_oxi::schedule(move |_| {
            tick(hooks);
            Ok::<_, nvim_oxi::Error>(())
        });
        Ok::<_, nvim_oxi::Error>(())
    })?;
    RUNTIME.with_borrow_mut(|rt| {
        *rt = Some(Runtime {
            sender,
            receiver,
            wake,
            _timer: timer,
        })
    });
    Ok(())
}

pub fn refresh(cwd: PathBuf) {
    let Some((sender, wake)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.wake.clone())))
    else {
        return;
    };
    let all = SESSIONS.with_borrow_mut(|s| {
        if s.cwd != cwd {
            s.cwd = cwd.clone();
            s.rows = None;
        }
        if s.inflight {
            return None;
        }
        s.inflight = true;
        s.updated_at = Some(now());
        Some(s.all)
    });
    let Some(all) = all else {
        return;
    };
    std::thread::spawn(move || {
        let rows = fetch::collect(&cwd, all, now());
        let _ = sender.send((cwd, all, rows));
        let _ = wake.send();
    });
}

fn drain(hooks: Hooks) {
    let messages: Vec<Message> = RUNTIME.with_borrow(|rt| {
        rt.as_ref()
            .map(|rt| rt.receiver.try_iter().collect())
            .unwrap_or_default()
    });
    if messages.is_empty() {
        return;
    }
    let changed = SESSIONS.with_borrow_mut(|s| {
        s.inflight = false;
        let mut changed = false;
        for (cwd, all, rows) in messages {
            // 取得中にcwdや表示範囲が変わった場合、古い結果は捨てる。
            if cwd != s.cwd || all != s.all {
                continue;
            }
            if s.rows.as_ref() != Some(&rows) {
                s.rows = Some(rows);
                changed = true;
            }
        }
        changed
    });
    if changed {
        (hooks.redraw)();
    }
}

fn tick(hooks: Hooks) {
    if !(hooks.active)() {
        return;
    }
    let due = SESSIONS.with_borrow(|s| s.updated_at.is_none_or(|t| now() - t >= REFRESH_SECONDS));
    if due && let Some(cwd) = (hooks.cwd)() {
        refresh(cwd);
    }
}

/// 表示範囲（このリポジトリ / 全ディレクトリ）を切り替える。
pub fn toggle_all() {
    let cwd = SESSIONS.with_borrow_mut(|s| {
        s.all = !s.all;
        s.rows = None;
        s.inflight = false;
        s.cwd.clone()
    });
    refresh(cwd);
}

pub fn home() -> Option<PathBuf> {
    fetch::home_dir()
}

/// 見出しと各行。`rows`がまだ無ければ`None`。
pub fn snapshot() -> (bool, Option<Vec<Row>>) {
    SESSIONS.with_borrow(|s| (s.all, s.rows.clone()))
}

/// terminal jobのpidに対応する行。
pub fn row_for_job(job_pid: u32) -> Option<Row> {
    SESSIONS.with_borrow(|s| {
        s.rows
            .as_ref()?
            .iter()
            .find(|r| r.matches_job(job_pid))
            .cloned()
    })
}
