//! Discussions欄の状態管理。`gh`は別スレッドで実行し、結果をlibuvのAsyncHandleでメインスレッドへ戻す。
//! DiscussionsはREST APIに一覧が無いため一覧もGraphQLで取る。GraphQLにはETagが無いので、
//! 自動更新はハーネスが表示されている間だけ5分ごとにする。詳細は開いたときだけ取り、
//! 一覧の更新時刻が変わっていなければ前回の内容を使う。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use model::{Detail, DiscussionLine, Listing, View};
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::model::{Fetch, poll_due};
use super::ci::now;

/// ハーネスを表示している間の一覧の更新間隔（秒）。
const POLL_SECONDS: i64 = 300;

#[derive(Default)]
struct Discussions {
    cwd: PathBuf,
    list: Option<Fetch<Listing>>,
    list_inflight: bool,
    /// 取得済みの詳細。cwdが変わったら捨てる。
    details: HashMap<u64, Detail>,
    /// 詳細を取得中で、届いたら開くDiscussion。
    opening: Option<u64>,
    updated_at: Option<i64>,
}

enum Response {
    List {
        cwd: PathBuf,
        result: Result<Listing, String>,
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
    static DISCUSSIONS: RefCell<Discussions> = RefCell::new(Discussions::default());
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
    let start = DISCUSSIONS.with_borrow_mut(|d| {
        if d.cwd != cwd {
            *d = Discussions {
                cwd: cwd.clone(),
                ..Discussions::default()
            };
        }
        if d.list_inflight {
            return false;
        }
        d.list_inflight = true;
        d.updated_at = Some(now());
        if d.list.is_none() {
            d.list = Some(Fetch::Loading);
        }
        true
    });
    if start {
        spawn(move || Response::List {
            result: fetch::list(&cwd),
            cwd,
        });
    }
}

fn tick(hooks: Hooks) {
    if !(hooks.visible)() {
        return;
    }
    let due = DISCUSSIONS
        .with_borrow(|d| poll_due(d.updated_at, now(), POLL_SECONDS).then(|| d.cwd.clone()));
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
    DISCUSSIONS.with_borrow_mut(|d| {
        for response in responses {
            match response {
                Response::List { cwd, result } => {
                    if cwd != d.cwd {
                        continue;
                    }
                    d.list_inflight = false;
                    d.list = Some(match result {
                        Ok(listing) => Fetch::Loaded(listing),
                        Err(err) => Fetch::Failed(err),
                    });
                }
                Response::Detail {
                    cwd,
                    number,
                    result,
                } => {
                    if cwd != d.cwd {
                        continue;
                    }
                    let wanted = d.opening == Some(number);
                    if wanted {
                        d.opening = None;
                    }
                    match result {
                        Ok(detail) => {
                            if wanted {
                                open = Some((number, model::render_detail(&detail, now())));
                            }
                            d.details.insert(number, *detail);
                        }
                        Err(err) => {
                            errors.push(format!("Discussion #{number} を取得できません: {err}"))
                        }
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
    let (cwd, cached, fetching) = DISCUSSIONS.with_borrow_mut(|d| {
        let listed = match &d.list {
            Some(Fetch::Loaded(Listing::Items(list))) => list
                .iter()
                .find(|i| i.number == number)
                .map(|i| i.updated_at.clone()),
            _ => None,
        };
        let cached = d
            .details
            .get(&number)
            .filter(|d| listed.as_deref() == Some(d.updated_at.as_str()))
            .map(|d| model::render_detail(d, now()));
        // 同じDiscussionを取得中なら、取得を重ねない。
        let fetching = d.opening == Some(number);
        if cached.is_none() {
            d.opening = Some(number);
        }
        (d.cwd.clone(), cached, fetching)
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

/// Discussions欄の行。
pub fn lines() -> Vec<(String, DiscussionLine)> {
    DISCUSSIONS.with_borrow(|d| {
        model::render(&View {
            list: d.list.as_ref(),
            now: now(),
            updated_at: d.updated_at,
            opening: d.opening,
        })
    })
}
