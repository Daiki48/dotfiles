//! 通知欄の状態管理。`gh`は別スレッドで実行し、結果をlibuvのAsyncHandleでメインスレッドへ戻す。
//! 未読の通知はハーネスが表示されている間だけ60秒ごと（GitHubが示す間隔）にETag付きで
//! 取り直し、REST APIの残りが少なければ自動更新を止める。自分の操作は通知されないため、
//! 他の人の動きとCIの結果を知る受信箱として使う。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use model::{Notification, NotificationLine, Scope, View};
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::model::{Fetch, poll_due};
use super::ci::{self, now};
use super::github::Fetched;

/// ハーネスを表示している間の更新間隔（秒）。GitHubの`X-Poll-Interval`に合わせる。
const POLL_SECONDS: i64 = 60;

#[derive(Default)]
struct Notifications {
    cwd: PathBuf,
    scope: Scope,
    list: Option<Fetch<Vec<Notification>>>,
    /// `(cwd, 範囲)`ごとの前回の一覧とETag。304のときに再利用する。
    cache: HashMap<(PathBuf, Scope), (String, Vec<Notification>)>,
    inflight: bool,
    /// ハーネスを開いたリポジトリの`owner/name`。
    repository: Option<String>,
    updated_at: Option<i64>,
}

enum Response {
    List {
        cwd: PathBuf,
        scope: Scope,
        result: Result<Fetched<Vec<Notification>>, String>,
    },
    Read {
        thread: String,
        result: Result<(), String>,
    },
    Repository {
        cwd: PathBuf,
        name: Option<String>,
    },
}

struct Runtime {
    sender: Sender<Response>,
    receiver: Receiver<Response>,
    wake: AsyncHandle,
    _timer: TimerHandle,
}

thread_local! {
    static NOTIFICATIONS: RefCell<Notifications> = RefCell::new(Notifications::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    pub visible: fn() -> bool,
    pub redraw: fn(),
    /// 失敗を知らせる。
    pub error: fn(String),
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

fn spawn<F>(work: F)
where
    F: FnOnce() -> Response + Send + 'static,
{
    let Some((sender, wake)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.wake.clone())))
    else {
        return;
    };
    std::thread::spawn(move || {
        let _ = sender.send(work());
        let _ = wake.send();
    });
}

/// 一覧を取り直す。前回の取得が終わっていなければ何もしない。
pub fn refresh(cwd: PathBuf) {
    let start = NOTIFICATIONS.with_borrow_mut(|n| {
        let moved = n.cwd != cwd;
        if moved {
            *n = Notifications {
                cwd: cwd.clone(),
                scope: n.scope,
                cache: std::mem::take(&mut n.cache),
                ..Notifications::default()
            };
        }
        if n.inflight {
            return None;
        }
        n.inflight = true;
        n.updated_at = Some(now());
        if n.list.is_none() {
            n.list = Some(Fetch::Loading);
        }
        let etag = n.cache.get(&(cwd.clone(), n.scope)).map(|(e, _)| e.clone());
        Some((n.scope, etag, moved || n.repository.is_none()))
    });
    let Some((scope, etag, lookup)) = start else {
        return;
    };
    if lookup {
        let dir = cwd.clone();
        spawn(move || Response::Repository {
            name: fetch::repository(&dir),
            cwd: dir,
        });
    }
    spawn(move || Response::List {
        result: fetch::list(&cwd, scope, etag.as_deref()),
        cwd,
        scope,
    });
}

fn paused() -> bool {
    super::prs::model::rate_low(ci::rate())
}

fn tick(hooks: Hooks) {
    if !(hooks.visible)() || paused() {
        return;
    }
    let due = NOTIFICATIONS
        .with_borrow(|n| poll_due(n.updated_at, now(), POLL_SECONDS).then(|| n.cwd.clone()));
    if let Some(cwd) = due {
        refresh(cwd);
    }
}

fn drain(hooks: Hooks) {
    let responses: Vec<Response> = RUNTIME.with_borrow(|rt| {
        rt.as_ref()
            .map(|rt| rt.receiver.try_iter().collect())
            .unwrap_or_default()
    });
    if responses.is_empty() {
        return;
    }
    let mut errors = Vec::new();
    let mut again = None;
    NOTIFICATIONS.with_borrow_mut(|n| {
        for response in responses {
            match response {
                Response::List { cwd, scope, result } => {
                    if cwd != n.cwd {
                        continue;
                    }
                    n.inflight = false;
                    // 取得中に`m`で範囲が変わっていたら、古い範囲の結果は捨てて取り直す。
                    if scope != n.scope {
                        again = Some(cwd);
                        continue;
                    }
                    n.list = Some(match result {
                        Ok(Fetched::NotModified) => Fetch::Loaded(
                            n.cache
                                .get(&(cwd, scope))
                                .map(|(_, items)| items.clone())
                                .unwrap_or_default(),
                        ),
                        Ok(Fetched::Body { etag, value }) => {
                            if let Some(etag) = etag {
                                n.cache.insert((cwd, scope), (etag, value.clone()));
                            }
                            Fetch::Loaded(value)
                        }
                        Err(err) => Fetch::Failed(err),
                    });
                }
                Response::Read { thread, result } => match result {
                    // 既読にした通知はすぐ一覧から外す。次の更新でも未読には戻らない。
                    Ok(()) => {
                        if let Some(Fetch::Loaded(items)) = n.list.as_mut() {
                            items.retain(|item| item.id != thread);
                        }
                        for (_, items) in n.cache.values_mut() {
                            items.retain(|item| item.id != thread);
                        }
                    }
                    Err(err) => errors.push(format!("通知を既読にできません: {err}")),
                },
                Response::Repository { cwd, name } => {
                    if cwd == n.cwd {
                        n.repository = name;
                    }
                }
            }
        }
    });
    for err in errors {
        (hooks.error)(err);
    }
    if let Some(cwd) = again {
        refresh(cwd);
    }
    (hooks.redraw)();
}

/// `m`: このリポジトリと全リポジトリを切り替えて取り直す。
pub fn cycle_scope() {
    let cwd = NOTIFICATIONS.with_borrow_mut(|n| {
        n.scope = n.scope.next();
        n.list = None;
        n.cwd.clone()
    });
    refresh(cwd);
}

/// `x`: 通知を既読にする。
pub fn mark_read(thread: String) {
    let cwd = NOTIFICATIONS.with_borrow(|n| n.cwd.clone());
    spawn(move || Response::Read {
        result: fetch::mark_read(&cwd, &thread),
        thread,
    });
}

/// ハーネスを開いたリポジトリの`owner/name`。取得できていなければ`None`。
pub fn repository() -> Option<String> {
    NOTIFICATIONS.with_borrow(|n| n.repository.clone())
}

/// 通知欄の行。
pub fn lines() -> Vec<(String, NotificationLine)> {
    let paused = paused();
    NOTIFICATIONS.with_borrow(|n| {
        model::render(&View {
            list: n.list.as_ref(),
            scope: n.scope,
            now: now(),
            updated_at: n.updated_at,
            paused,
        })
    })
}
