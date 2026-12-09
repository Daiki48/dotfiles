//! Git欄の状態管理。手元の`git`と`df`だけを使い、GitHub APIは使わない。
//! ハーネスが表示されている間だけ、5秒ごとに別スレッドで取り直す。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use model::{GitLine, GitState, LOG_FIRST, LOG_MORE, LogRequest, Section, Snapshot};
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::now;

/// 自動更新の間隔（秒）。
const REFRESH_SECONDS: i64 = 5;

struct Git {
    cwd: PathBuf,
    state: GitState,
    /// ログの取得条件。取得中に変わっても、次の取得から反映する。
    log: LogRequest,
    expanded: HashSet<Section>,
    inflight: bool,
    updated_at: Option<i64>,
}

impl Default for Git {
    fn default() -> Self {
        Self {
            cwd: PathBuf::new(),
            state: GitState::Loading,
            log: LogRequest::default(),
            // 変更の一覧は最初から開いておく。
            expanded: HashSet::from([Section::Changes]),
            inflight: false,
            updated_at: None,
        }
    }
}

type Message = (PathBuf, LogRequest, Result<Snapshot, String>);

struct Runtime {
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    wake: AsyncHandle,
    _timer: TimerHandle,
}

thread_local! {
    static GIT: RefCell<Git> = RefCell::new(Git::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    pub visible: fn() -> bool,
    pub redraw: fn(),
    /// 自動更新の対象にするcwd。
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

/// 取り直す。前回の取得が終わっていなければ何もしない。
pub fn refresh(cwd: PathBuf) {
    let Some((sender, wake)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.wake.clone())))
    else {
        return;
    };
    let start = GIT.with_borrow_mut(|git| {
        if git.cwd != cwd {
            git.cwd = cwd.clone();
            git.state = GitState::Loading;
        }
        if git.inflight {
            return None;
        }
        git.inflight = true;
        git.updated_at = Some(now());
        Some(git.log)
    });
    let Some(request) = start else {
        return;
    };
    std::thread::spawn(move || {
        let result = fetch::snapshot(&cwd, request);
        let _ = sender.send((cwd, request, result));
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
    let changed = GIT.with_borrow_mut(|git| {
        git.inflight = false;
        let mut changed = false;
        for (cwd, request, result) in messages {
            // 取得中にcwdが変わった場合、古い結果は捨てる。
            if cwd != git.cwd {
                continue;
            }
            // 取得中にログの条件が変わった場合も表示には使うが、すぐ取り直す。
            if request != git.log {
                git.updated_at = None;
            }
            let state = match result {
                Ok(snapshot) => GitState::Loaded(Box::new(snapshot)),
                Err(err) => GitState::Failed(err),
            };
            if state != git.state {
                git.state = state;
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
    if !(hooks.visible)() {
        return;
    }
    let due = GIT.with_borrow(|git| git.updated_at.is_none_or(|t| now() - t >= REFRESH_SECONDS));
    if due && let Some(cwd) = (hooks.cwd)() {
        refresh(cwd);
    }
}

/// Git欄の行。
pub fn lines() -> Vec<(String, GitLine)> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    GIT.with_borrow(|git| model::render(&git.state, git.log, &git.expanded, now(), home.as_deref()))
}

/// `m`: ログの対象を切り替え、最初の件数から取り直す。
pub fn cycle_log_target() {
    let cwd = GIT.with_borrow_mut(|git| {
        git.log = LogRequest {
            target: git.log.target.next(),
            limit: LOG_FIRST,
        };
        git.cwd.clone()
    });
    refresh(cwd);
}

/// 「さらに読み込む」: 古いcommitを足して取り直す。
pub fn load_more() {
    let cwd = GIT.with_borrow_mut(|git| {
        git.log.limit += LOG_MORE;
        git.cwd.clone()
    });
    refresh(cwd);
}

pub fn toggle(section: Section) {
    GIT.with_borrow_mut(|git| {
        if !git.expanded.remove(&section) {
            git.expanded.insert(section);
        }
    });
}

pub fn expand(section: Section) {
    GIT.with_borrow_mut(|git| {
        git.expanded.insert(section);
    });
}

pub fn collapse(section: Section) {
    GIT.with_borrow_mut(|git| {
        git.expanded.remove(&section);
    });
}

pub fn is_expanded(section: Section) -> bool {
    GIT.with_borrow(|git| git.expanded.contains(&section))
}

/// 取得済みなら未commitの変更件数。
pub fn change_count() -> Option<usize> {
    GIT.with_borrow(|git| match &git.state {
        GitState::Loaded(snapshot) => Some(snapshot.status.changes.len()),
        _ => None,
    })
}
