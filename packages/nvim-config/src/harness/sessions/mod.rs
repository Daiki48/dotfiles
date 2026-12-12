//! Sessions欄とwinbarの状態管理。各エージェントの保存ファイルと`/proc`を読むだけで、APIは使わない。
//! ハーネスかエージェントのterminalが表示されている間だけ、5秒ごとに別スレッドで取り直す。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use crate::nvim::{self, Timer};

use model::Row;

use super::ci::now;

/// 自動更新の間隔（秒）。
const REFRESH_SECONDS: i64 = 5;

struct Sessions {
    cwd: PathBuf,
    all: bool,
    rows: Option<Vec<Row>>,
    /// 表示する最大件数。
    limit: usize,
    inflight: bool,
    updated_at: Option<i64>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            cwd: PathBuf::new(),
            all: false,
            rows: None,
            limit: model::PAGE_SIZE,
            inflight: false,
            updated_at: None,
        }
    }
}

type Message = (PathBuf, bool, Vec<Row>);

struct Runtime {
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    hooks: Hooks,
    _timer: Timer,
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

pub fn init(hooks: Hooks) -> nvim::Result<()> {
    if RUNTIME.with_borrow(Option::is_some) {
        return Ok(());
    }
    let (sender, receiver) = channel();
    let timer = Timer::repeat(Duration::from_secs(1), move || tick(hooks))?;
    RUNTIME.with_borrow_mut(|rt| {
        *rt = Some(Runtime {
            sender,
            receiver,
            hooks,
            _timer: timer,
        })
    });
    Ok(())
}

pub fn refresh(cwd: PathBuf) {
    let Some((sender, hooks)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.hooks)))
    else {
        return;
    };
    let all = SESSIONS.with_borrow_mut(|s| {
        if s.cwd != cwd {
            s.cwd = cwd.clone();
            s.rows = None;
            s.limit = model::PAGE_SIZE;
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
    nvim::spawn(
        move || {
            let rows = fetch::collect(&cwd, all, now());
            let _ = sender.send((cwd, all, rows));
        },
        move || drain(hooks),
    );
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
        s.limit = model::PAGE_SIZE;
        s.inflight = false;
        s.cwd.clone()
    });
    refresh(cwd);
}

/// 表示件数を切り替える。行は取得済みのものを使うため、取り直さない。
pub fn page(paging: model::Paging) {
    SESSIONS.with_borrow_mut(|s| {
        s.limit = match paging {
            model::Paging::More => s.limit + model::PAGE_SIZE,
            model::Paging::Latest => model::PAGE_SIZE,
        }
    });
}

pub fn home() -> Option<PathBuf> {
    fetch::home_dir()
}

/// 表示範囲、全行、表示する最大件数。`rows`がまだ無ければ`None`。
pub fn snapshot() -> (bool, Option<Vec<Row>>, usize) {
    SESSIONS.with_borrow(|s| (s.all, s.rows.clone(), s.limit))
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
