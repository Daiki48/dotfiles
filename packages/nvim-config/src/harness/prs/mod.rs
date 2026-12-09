//! PR欄の状態管理。`gh`は別スレッドで実行し、結果をlibuvのAsyncHandleでメインスレッドへ戻す。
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

use model::{Detail, DetailView, DiffSource, DiffTarget, FilePair, PrLine, Pull, View};
use nvim_oxi::libuv::{AsyncHandle, TimerHandle};

use super::ci::model::{Fetch, poll_due};
use super::ci::{self, now};
use super::github::Fetched;

/// ハーネスを表示している間の一覧の更新間隔（秒）。
const POLL_SECONDS: i64 = 60;

#[derive(Default)]
struct Prs {
    cwd: PathBuf,
    list: Option<Fetch<Vec<Pull>>>,
    /// cwdごとの前回の一覧とETag。304のときに再利用する。
    list_cache: HashMap<PathBuf, (String, Vec<Pull>)>,
    list_inflight: bool,
    /// 取得済みの詳細。cwdが変わったら捨てる。
    details: HashMap<u64, Detail>,
    /// 詳細を取得中で、届いたら開くPR。
    opening: Option<u64>,
    updated_at: Option<i64>,
}

enum Response {
    List {
        cwd: PathBuf,
        result: Result<Fetched<Vec<Pull>>, String>,
    },
    Detail {
        cwd: PathBuf,
        number: u64,
        result: Result<Box<Detail>, String>,
    },
    Diff {
        number: u64,
        result: Result<Diff, String>,
    },
}

/// 取得したdiff。
pub enum Diff {
    Patch(Vec<String>),
    File(FilePair),
}

struct Runtime {
    sender: Sender<Response>,
    receiver: Receiver<Response>,
    wake: AsyncHandle,
    _timer: TimerHandle,
}

thread_local! {
    static PRS: RefCell<Prs> = RefCell::new(Prs::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    pub visible: fn() -> bool,
    pub redraw: fn(),
    /// 詳細を読み取り専用bufferで開く。
    pub open_detail: fn(DetailView),
    /// 取得したdiffを開く。
    pub open_diff: fn(u64, Diff),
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
    let etag = PRS.with_borrow_mut(|prs| {
        if prs.cwd != cwd {
            *prs = Prs {
                cwd: cwd.clone(),
                list_cache: std::mem::take(&mut prs.list_cache),
                ..Prs::default()
            };
        }
        if prs.list_inflight {
            return None;
        }
        prs.list_inflight = true;
        prs.updated_at = Some(now());
        if prs.list.is_none() {
            prs.list = Some(Fetch::Loading);
        }
        Some(prs.list_cache.get(&cwd).map(|(etag, _)| etag.clone()))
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
    model::rate_low(ci::rate())
}

fn tick(hooks: Hooks) {
    if !(hooks.visible)() || paused() {
        return;
    }
    let due = PRS
        .with_borrow(|prs| poll_due(prs.updated_at, now(), POLL_SECONDS).then(|| prs.cwd.clone()));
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
    let mut diffs = Vec::new();
    let mut errors = Vec::new();
    PRS.with_borrow_mut(|prs| {
        for response in responses {
            match response {
                Response::List { cwd, result } => {
                    if cwd != prs.cwd {
                        continue;
                    }
                    prs.list_inflight = false;
                    prs.list = Some(match result {
                        Ok(Fetched::NotModified) => Fetch::Loaded(
                            prs.list_cache
                                .get(&cwd)
                                .map(|(_, pulls)| pulls.clone())
                                .unwrap_or_default(),
                        ),
                        Ok(Fetched::Body { etag, value }) => {
                            if let Some(etag) = etag {
                                prs.list_cache.insert(cwd, (etag, value.clone()));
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
                    if cwd != prs.cwd {
                        continue;
                    }
                    let wanted = prs.opening == Some(number);
                    if wanted {
                        prs.opening = None;
                    }
                    match result {
                        Ok(detail) => {
                            if wanted {
                                open = Some(model::detail_view(&detail, now()));
                            }
                            prs.details.insert(number, *detail);
                        }
                        Err(err) => errors.push(format!("PR #{number} を取得できません: {err}")),
                    }
                }
                Response::Diff { number, result } => match result {
                    Ok(diff) => diffs.push((number, diff)),
                    Err(err) => errors.push(format!("PR #{number} のdiffを作れません: {err}")),
                },
            }
        }
    });
    for err in errors {
        (hooks.error)(err);
    }
    (hooks.redraw)();
    if let Some(view) = open {
        (hooks.open_detail)(view);
    }
    for (number, diff) in diffs {
        (hooks.open_diff)(number, diff);
    }
}

/// diffを別スレッドで作る。手元に無いcommitは`origin`から取得するため時間がかかることがある。
pub fn request_diff(source: DiffSource, target: DiffTarget) {
    let cwd = PRS.with_borrow(|prs| prs.cwd.clone());
    spawn(move || Response::Diff {
        number: source.number,
        result: match &target {
            DiffTarget::Patch => fetch::patch(&cwd, &source).map(Diff::Patch),
            DiffTarget::File(path) => fetch::file_pair(&cwd, &source, path).map(Diff::File),
        },
    });
}

/// 詳細。一覧の更新時刻と同じ版を取得済みなら、それを返す。
/// 未取得か古ければ取得を始め、届いたら`open_detail`で開く。
pub fn open(number: u64) -> Option<DetailView> {
    let (cwd, cached, fetching) = PRS.with_borrow_mut(|prs| {
        let listed = match &prs.list {
            Some(Fetch::Loaded(pulls)) => pulls
                .iter()
                .find(|p| p.number == number)
                .map(|p| p.updated_at.clone()),
            _ => None,
        };
        let cached = prs
            .details
            .get(&number)
            .filter(|d| listed.as_deref() == Some(d.updated_at.as_str()))
            .map(|d| model::detail_view(d, now()));
        // 同じPRを取得中なら、取得を重ねない。
        let fetching = prs.opening == Some(number);
        if cached.is_none() {
            prs.opening = Some(number);
        }
        (prs.cwd.clone(), cached, fetching)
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

/// PR欄の行。
pub fn lines() -> Vec<(String, PrLine)> {
    let paused = paused();
    PRS.with_borrow(|prs| {
        model::render(&View {
            list: prs.list.as_ref(),
            now: now(),
            updated_at: prs.updated_at,
            opening: prs.opening,
            paused,
        })
    })
}

/// 取得済みの詳細を捨てる。コメントを投稿した後、次に開くときに取り直す。
pub fn forget(number: u64) {
    PRS.with_borrow_mut(|prs| {
        prs.details.remove(&number);
    });
}
