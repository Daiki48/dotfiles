//! Issue欄の状態管理。`gh`は別スレッドで実行し、結果をlibuvのAsyncHandleでメインスレッドへ戻す。
//! 一覧はハーネスが表示されている間だけ60秒ごとにETag付きで取り直し、REST APIの残りが
//! 少なければ自動更新を止める。詳細は開いたときだけGraphQLで取り、一覧の更新時刻が
//! 変わっていなければ前回の内容を使う。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use model::{Detail, Issue, IssueLine, View};
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::model::{Fetch, poll_due};
use super::ci::{self, now};
use super::github::Fetched;

/// ハーネスを表示している間の一覧の更新間隔（秒）。
const POLL_SECONDS: i64 = 60;

#[derive(Default)]
struct Issues {
    cwd: PathBuf,
    list: Option<Fetch<Vec<Issue>>>,
    /// cwdごとの前回の一覧とETag。304のときに再利用する。
    list_cache: HashMap<PathBuf, (String, Vec<Issue>)>,
    list_inflight: bool,
    /// 取得済みの詳細。cwdが変わったら捨てる。
    details: HashMap<u64, Detail>,
    /// 詳細を取得中で、届いたら開くIssue。
    opening: Option<u64>,
    updated_at: Option<i64>,
}

enum Response {
    List {
        cwd: PathBuf,
        result: Result<Fetched<Vec<Issue>>, String>,
    },
    Detail {
        cwd: PathBuf,
        number: u64,
        result: Result<Box<Detail>, String>,
    },
}

struct Runtime {
    sender: Sender<Response>,
    receiver: Receiver<Response>,
    wake: AsyncHandle,
    _timer: TimerHandle,
}

thread_local! {
    static ISSUES: RefCell<Issues> = RefCell::new(Issues::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    pub visible: fn() -> bool,
    pub redraw: fn(),
    /// 詳細を読み取り専用bufferで開く。
    pub open_detail: fn(u64, Vec<String>),
    /// 取得の失敗を知らせる。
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
    let etag = ISSUES.with_borrow_mut(|issues| {
        if issues.cwd != cwd {
            *issues = Issues {
                cwd: cwd.clone(),
                list_cache: std::mem::take(&mut issues.list_cache),
                ..Issues::default()
            };
        }
        if issues.list_inflight {
            return None;
        }
        issues.list_inflight = true;
        issues.updated_at = Some(now());
        if issues.list.is_none() {
            issues.list = Some(Fetch::Loading);
        }
        Some(issues.list_cache.get(&cwd).map(|(etag, _)| etag.clone()))
    });
    let Some(etag) = etag else {
        return;
    };
    spawn(move || Response::List {
        result: fetch::list(&cwd, etag.as_deref()),
        cwd,
    });
}

/// 自動更新を止めるか。REST APIの残りはCI欄が取得した値を使う。
fn paused() -> bool {
    super::prs::model::rate_low(ci::rate())
}

fn tick(hooks: Hooks) {
    if !(hooks.visible)() || paused() {
        return;
    }
    let due = ISSUES.with_borrow(|issues| {
        poll_due(issues.updated_at, now(), POLL_SECONDS).then(|| issues.cwd.clone())
    });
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
    let mut open = None;
    let mut errors = Vec::new();
    ISSUES.with_borrow_mut(|issues| {
        for response in responses {
            match response {
                Response::List { cwd, result } => {
                    if cwd != issues.cwd {
                        continue;
                    }
                    issues.list_inflight = false;
                    issues.list = Some(match result {
                        Ok(Fetched::NotModified) => Fetch::Loaded(
                            issues
                                .list_cache
                                .get(&cwd)
                                .map(|(_, issues)| issues.clone())
                                .unwrap_or_default(),
                        ),
                        Ok(Fetched::Body { etag, value }) => {
                            if let Some(etag) = etag {
                                issues.list_cache.insert(cwd, (etag, value.clone()));
                            }
                            Fetch::Loaded(value)
                        }
                        Err(err) => Fetch::Failed(err),
                    });
                }
                Response::Detail {
                    cwd,
                    number,
                    result,
                } => {
                    if cwd != issues.cwd {
                        continue;
                    }
                    let wanted = issues.opening == Some(number);
                    if wanted {
                        issues.opening = None;
                    }
                    match result {
                        Ok(detail) => {
                            if wanted {
                                open = Some((number, model::render_detail(&detail, now())));
                            }
                            issues.details.insert(number, *detail);
                        }
                        Err(err) => errors.push(format!("Issue #{number} を取得できません: {err}")),
                    }
                }
            }
        }
    });
    for err in errors {
        (hooks.error)(err);
    }
    (hooks.redraw)();
    if let Some((number, lines)) = open {
        (hooks.open_detail)(number, lines);
    }
}

/// 詳細。一覧の更新時刻と同じ版を取得済みなら、それを返す。
/// 未取得か古ければ取得を始め、届いたら`open_detail`で開く。
pub fn open(number: u64) -> Option<Vec<String>> {
    let (cwd, cached, fetching) = ISSUES.with_borrow_mut(|issues| {
        let listed = match &issues.list {
            Some(Fetch::Loaded(list)) => list
                .iter()
                .find(|i| i.number == number)
                .map(|i| i.updated_at.clone()),
            _ => None,
        };
        let cached = issues
            .details
            .get(&number)
            .filter(|d| listed.as_deref() == Some(d.updated_at.as_str()))
            .map(|d| model::render_detail(d, now()));
        // 同じIssueを取得中なら、取得を重ねない。
        let fetching = issues.opening == Some(number);
        if cached.is_none() {
            issues.opening = Some(number);
        }
        (issues.cwd.clone(), cached, fetching)
    });
    if cached.is_none() && !fetching {
        spawn(move || Response::Detail {
            result: fetch::detail(&cwd, number).map(Box::new),
            cwd,
            number,
        });
    }
    cached
}

/// Issue欄の行。
pub fn lines() -> Vec<(String, IssueLine)> {
    let paused = paused();
    ISSUES.with_borrow(|issues| {
        model::render(&View {
            list: issues.list.as_ref(),
            now: now(),
            updated_at: issues.updated_at,
            opening: issues.opening,
            paused,
        })
    })
}

/// 取得済みの詳細を捨てる。コメントを投稿した後、次に開くときに取り直す。
pub fn forget(number: u64) {
    ISSUES.with_borrow_mut(|issues| {
        issues.details.remove(&number);
    });
}
