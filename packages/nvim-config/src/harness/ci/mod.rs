//! CI欄の状態管理。`gh`は別スレッドで実行し、結果を`nvim::spawn`でメインスレッドへ戻す。
//! ハーネスが表示されている間は30秒ごとに一覧を取り直し、表示後に始まったrunも拾う。
//! 実行中・保留のrunがある間は、経過時間を進めるため毎秒再描画する。
//! 一覧のrunはjobも取得し、Durationをjobが動いた時間で出す。完了したrunのjobは変わらないため
//! 1回だけ取る。一覧の末尾の「さらに読み込む」で古いrunを足し、更新は最新のページだけ行う。

mod fetch;
pub mod model;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::nvim::{self, Timer};

use super::github::Fetched;
use fetch::Response;
use model::{CiLine, Fetch, Job, JobLog, Link, Links, More, Node, Run, Target, View};

/// ハーネスを表示している間の更新間隔（秒）。変化がなければ304でAPI回数を消費しない。
const POLL_SECONDS: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Runs,
    More,
    Jobs(u64),
    Log(u64),
    Links(u64),
}

#[derive(Default)]
struct Ci {
    cwd: PathBuf,
    target: Target,
    /// 今のbranch名。対象が今のbranchのときに取得し、見出しに使う。
    branch: Option<String>,
    runs: Option<Fetch<Vec<Run>>>,
    /// 「さらに読み込む」で足した古いrunと、取得済みのページ数（最新のページを除く）。
    older: Vec<Run>,
    older_pages: usize,
    more: More,
    /// `(cwd, branch)`ごとの前回の一覧とETag。304のときに再利用する。
    runs_cache: HashMap<(PathBuf, Option<String>), (String, Vec<Run>)>,
    jobs: HashMap<u64, Fetch<Vec<Job>>>,
    jobs_etag: HashMap<u64, String>,
    logs: HashMap<u64, Fetch<JobLog>>,
    /// runごとの関連PR・Issue。commitの関連はほぼ変わらないため、展開したときに1回だけ取る。
    links: HashMap<u64, Fetch<Links>>,
    expanded: HashSet<Node>,
    /// jobの取得後に失敗箇所を自動展開するrun。
    auto_expand: HashSet<u64>,
    inflight: HashSet<Key>,
    rate: Option<(u64, u64)>,
    updated_at: Option<i64>,
    /// 取得後に全文を開くjobとstep。
    pending_open: Option<(u64, Option<u64>)>,
}

struct Runtime {
    sender: Sender<Response>,
    receiver: Receiver<Response>,
    hooks: Hooks,
    _timer: Timer,
}

thread_local! {
    static CI: RefCell<Ci> = RefCell::new(Ci::default());
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

/// ハーネスとのつなぎ込み。
#[derive(Clone, Copy)]
pub struct Hooks {
    /// ハーネスが表示されているか。
    pub visible: fn() -> bool,
    /// ハーネスを再描画する。
    pub redraw: fn(),
    /// ログ全文をbufferで開く。
    pub open_log: fn(u64, Vec<String>, usize),
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 結果を受け取るchannelと毎秒のtimerを用意する。2回目以降は何もしない。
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

/// 同じ取得が進行中でなければ、別スレッドで実行する。
fn spawn<F>(ci: &mut Ci, key: Key, work: F)
where
    F: FnOnce() -> Vec<Response> + Send + 'static,
{
    if !ci.inflight.insert(key) {
        return;
    }
    let Some((sender, hooks)) =
        RUNTIME.with_borrow(|rt| rt.as_ref().map(|rt| (rt.sender.clone(), rt.hooks)))
    else {
        ci.inflight.remove(&key);
        return;
    };
    nvim::spawn(
        move || {
            for response in work() {
                let _ = sender.send(response);
            }
        },
        move || drain(hooks),
    );
}

fn request_runs(ci: &mut Ci) {
    let cwd = ci.cwd.clone();
    let target = ci.target;
    let etags: HashMap<Option<String>, String> = ci
        .runs_cache
        .iter()
        .filter(|((dir, _), _)| *dir == cwd)
        .map(|((_, branch), (etag, _))| (branch.clone(), etag.clone()))
        .collect();
    if ci.runs.is_none() {
        ci.runs = Some(Fetch::Loading);
    }
    spawn(ci, Key::Runs, move || {
        let branch = fetch::resolve_branch(&cwd, target);
        let result = match &branch {
            Ok(b) => fetch::runs(&cwd, b.as_deref(), 1, etags.get(b).map(String::as_str)),
            Err(err) => Err(err.clone()),
        };
        vec![
            Response::Runs {
                target,
                branch,
                result,
            },
            Response::Rate(fetch::rate(&cwd)),
        ]
    });
}

/// 次の古いページを取りに行く。
fn request_more(ci: &mut Ci) {
    if !matches!(ci.runs, Some(Fetch::Loaded(_))) || ci.more == More::Exhausted {
        return;
    }
    let cwd = ci.cwd.clone();
    let target = ci.target;
    let page = ci.older_pages + 2;
    ci.more = More::Loading;
    spawn(ci, Key::More, move || {
        let result = fetch::resolve_branch(&cwd, target).and_then(|branch| {
            let size = fetch::page_size(branch.as_deref());
            match fetch::runs(&cwd, branch.as_deref(), page, None)? {
                Fetched::Body { value, .. } => Ok((size, value)),
                Fetched::NotModified => Ok((size, Vec::new())),
            }
        });
        vec![Response::More {
            target,
            page,
            result,
        }]
    });
}

/// 表示中のrunのうち、jobを取り直すもの。展開中のrunと実行中のrunは毎回、
/// それ以外はまだ取得していなければ取る。
fn request_run_jobs(ci: &mut Ci) {
    let wanted: Vec<u64> = all_runs(ci)
        .into_iter()
        .filter(|r| {
            ci.expanded.contains(&Node::Run(r.id))
                || r.state().is_active()
                || !matches!(ci.jobs.get(&r.id), Some(Fetch::Loaded(_)))
        })
        .map(|r| r.id)
        .collect();
    for run in wanted {
        request_jobs(ci, run);
    }
}

fn request_jobs(ci: &mut Ci, run: u64) {
    let cwd = ci.cwd.clone();
    let etag = ci
        .jobs_etag
        .get(&run)
        .filter(|_| matches!(ci.jobs.get(&run), Some(Fetch::Loaded(_))))
        .cloned();
    ci.jobs.entry(run).or_insert(Fetch::Loading);
    spawn(ci, Key::Jobs(run), move || {
        vec![Response::Jobs {
            run,
            result: fetch::jobs(&cwd, run, etag.as_deref()),
        }]
    });
}

fn request_log(ci: &mut Ci, job: u64) {
    if matches!(ci.logs.get(&job), Some(Fetch::Loaded(_) | Fetch::Loading)) {
        return;
    }
    let cwd = ci.cwd.clone();
    ci.logs.insert(job, Fetch::Loading);
    spawn(ci, Key::Log(job), move || {
        vec![Response::Log {
            job,
            result: fetch::log(&cwd, job),
        }]
    });
}

/// 関連のPR・Issueを取りに行く。取得済み・取得中なら何もせず、失敗していれば取り直す。
fn request_links(ci: &mut Ci, run: u64) {
    if matches!(ci.links.get(&run), Some(Fetch::Loaded(_) | Fetch::Loading)) {
        return;
    }
    let Some(sha) = all_runs(ci)
        .iter()
        .find(|r| r.id == run)
        .map(|r| r.head_sha.clone())
        .filter(|sha| !sha.is_empty())
    else {
        return;
    };
    let cwd = ci.cwd.clone();
    ci.links.insert(run, Fetch::Loading);
    spawn(ci, Key::Links(run), move || {
        vec![Response::Links {
            run,
            result: fetch::links(&cwd, &sha),
        }]
    });
}

fn find_job(ci: &Ci, job: u64) -> Option<&Job> {
    ci.jobs.values().find_map(|fetch| match fetch {
        Fetch::Loaded(jobs) => jobs.iter().find(|j| j.id == job),
        _ => None,
    })
}

/// 展開中の完了済みjobで、ログが未取得のものを取りに行く。
fn request_visible_logs(ci: &mut Ci) {
    let wanted: Vec<u64> = ci
        .expanded
        .iter()
        .filter_map(|node| match node {
            Node::Step { job, .. } => Some(*job),
            _ => None,
        })
        .filter(|job| find_job(ci, *job).is_some_and(|j| !j.state().is_active()))
        .collect();
    for job in wanted {
        request_log(ci, job);
    }
}

fn runs_loaded(ci: &Ci) -> &[Run] {
    match &ci.runs {
        Some(Fetch::Loaded(runs)) => runs,
        _ => &[],
    }
}

/// 最新のページと読み足した古いrun。
fn all_runs(ci: &Ci) -> Vec<&Run> {
    model::merge_runs(runs_loaded(ci), &ci.older)
}

/// 読み足した分を捨て、最新のページだけに戻す。
fn reset_older(ci: &mut Ci) {
    ci.older.clear();
    ci.older_pages = 0;
    ci.more = More::Available;
    ci.inflight.remove(&Key::More);
}

/// 一覧を更新する。展開中のrunのjobも続けて取り直す（変化がなければ304で回数を消費しない）。
pub fn refresh(cwd: PathBuf) {
    CI.with_borrow_mut(|ci| {
        if ci.cwd != cwd {
            *ci = Ci {
                cwd,
                runs_cache: std::mem::take(&mut ci.runs_cache),
                ..Ci::default()
            };
        }
        ci.updated_at = Some(now());
        // 展開中のrunのjobは、一覧の取得後にまとめて取り直す。
        request_runs(ci);
    });
}

/// 最後の更新から`seconds`秒以上経っていれば更新する。
pub fn refresh_if_stale(cwd: PathBuf, seconds: i64) {
    let stale =
        CI.with_borrow(|ci| ci.cwd != cwd || ci.updated_at.is_none_or(|t| now() - t >= seconds));
    if stale {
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
    CI.with_borrow_mut(|ci| {
        for response in responses {
            apply(ci, response, &mut open);
        }
        request_visible_logs(ci);
    });
    if let Some((job, lines, offset)) = open {
        (hooks.open_log)(job, lines, offset);
    }
    (hooks.redraw)();
}

fn apply(ci: &mut Ci, response: Response, open: &mut Option<(u64, Vec<String>, usize)>) {
    match response {
        Response::Runs {
            target,
            branch,
            result,
        } => {
            ci.inflight.remove(&Key::Runs);
            // 取得中に`m`で対象が変わっていたら、古い対象の結果は捨てて取り直す。
            if target != ci.target {
                request_runs(ci);
                return;
            }
            if let (Target::Current, Ok(Some(current))) = (target, &branch) {
                ci.branch = Some(current.clone());
            }
            ci.runs = Some(match (&branch, result) {
                (_, Err(err)) => Fetch::Failed(err),
                (Ok(b), Ok(Fetched::NotModified)) => {
                    let key = (ci.cwd.clone(), b.clone());
                    Fetch::Loaded(
                        ci.runs_cache
                            .get(&key)
                            .map(|c| c.1.clone())
                            .unwrap_or_default(),
                    )
                }
                (Ok(b), Ok(Fetched::Body { etag, value })) => {
                    if let Some(etag) = etag {
                        ci.runs_cache
                            .insert((ci.cwd.clone(), b.clone()), (etag, value.clone()));
                    }
                    Fetch::Loaded(value)
                }
                (Err(err), Ok(_)) => Fetch::Failed(err.clone()),
            });
            // 最新のページが1ページに満たなければ、それ以上古いrunは無い。
            if ci.older_pages == 0 && matches!(ci.more, More::Available | More::Exhausted) {
                let size = fetch::page_size(branch.as_ref().ok().and_then(Option::as_deref));
                ci.more = if runs_loaded(ci).len() < size {
                    More::Exhausted
                } else {
                    More::Available
                };
            }
            request_run_jobs(ci);
        }
        Response::More {
            target,
            page,
            result,
        } => {
            ci.inflight.remove(&Key::More);
            // 取得中に対象が変わった、または読み足しを捨てた後の結果は使わない。
            if target != ci.target || page != ci.older_pages + 2 {
                return;
            }
            match result {
                Ok((size, runs)) => {
                    ci.more = if runs.len() < size {
                        More::Exhausted
                    } else {
                        More::Available
                    };
                    ci.older_pages += 1;
                    ci.older.extend(runs);
                    request_run_jobs(ci);
                }
                Err(err) => ci.more = More::Failed(err),
            }
        }
        Response::Jobs { run, result } => {
            ci.inflight.remove(&Key::Jobs(run));
            match result {
                Ok(Fetched::NotModified) => {}
                Ok(Fetched::Body { etag, value }) => {
                    if let Some(etag) = etag {
                        ci.jobs_etag.insert(run, etag);
                    }
                    ci.jobs.insert(run, Fetch::Loaded(value));
                }
                Err(err) => {
                    ci.jobs.insert(run, Fetch::Failed(err));
                }
            }
            if ci.auto_expand.remove(&run)
                && let Some(Fetch::Loaded(jobs)) = ci.jobs.get(&run)
            {
                let path = model::failure_path(jobs);
                ci.expanded.extend(path);
            }
        }
        Response::Log { job, result } => {
            ci.inflight.remove(&Key::Log(job));
            let fetched = match result {
                Ok(raw) => {
                    let steps = find_job(ci, job)
                        .map(|j| j.steps.clone())
                        .unwrap_or_default();
                    Fetch::Loaded(model::split_log(&raw, &steps))
                }
                Err(err) => Fetch::Failed(err),
            };
            if let (Some((want, step)), Fetch::Loaded(log)) = (ci.pending_open, &fetched)
                && want == job
            {
                let offset = step.and_then(|s| log.offsets.get(&s).copied()).unwrap_or(0);
                *open = Some((job, log.lines.clone(), offset));
                ci.pending_open = None;
            }
            ci.logs.insert(job, fetched);
        }
        Response::Links { run, result } => {
            ci.inflight.remove(&Key::Links(run));
            ci.links.insert(
                run,
                match result {
                    Ok(links) => Fetch::Loaded(links),
                    Err(err) => Fetch::Failed(err),
                },
            );
        }
        Response::Rate(rate) => {
            if rate.is_some() {
                ci.rate = rate;
            }
        }
    }
}

fn has_active(ci: &Ci) -> bool {
    all_runs(ci).iter().any(|r| r.state().is_active())
}

fn tick(hooks: Hooks) {
    if !(hooks.visible)() {
        return;
    }
    let (active, poll) = CI.with_borrow(|ci| {
        let active = has_active(ci);
        let poll = model::poll_due(ci.updated_at, now(), POLL_SECONDS);
        (active, poll)
    });
    if poll {
        let cwd = CI.with_borrow(|ci| ci.cwd.clone());
        refresh(cwd);
    }
    if active {
        (hooks.redraw)();
    }
}

/// CI欄の行。
pub fn lines() -> Vec<(String, CiLine)> {
    CI.with_borrow(|ci| {
        let label = ci.target.label(ci.branch.as_deref().unwrap_or(""));
        model::render(&View {
            branch: &label,
            runs: ci.runs.as_ref(),
            older: &ci.older,
            more: &ci.more,
            jobs: &ci.jobs,
            links: &ci.links,
            logs: &ci.logs,
            expanded: &ci.expanded,
            now: now(),
            rate: ci.rate,
            updated_at: ci.updated_at,
        })
    })
}

/// nodeを開く。runならjob、stepならログを取りに行く。
pub fn expand(node: Node) {
    CI.with_borrow_mut(|ci| {
        if node == Node::More {
            request_more(ci);
            return;
        }
        if node == Node::Less {
            reset_older(ci);
            return;
        }
        if !ci.expanded.insert(node) {
            return;
        }
        match node {
            Node::Run(run) => {
                request_links(ci, run);
                let failed = all_runs(ci)
                    .iter()
                    .any(|r| r.id == run && r.state() == model::State::Failure);
                if failed {
                    ci.auto_expand.insert(run);
                }
                match ci.jobs.get(&run) {
                    Some(Fetch::Loaded(jobs)) if failed => {
                        let path = model::failure_path(jobs);
                        ci.expanded.extend(path);
                        ci.auto_expand.remove(&run);
                        request_visible_logs(ci);
                    }
                    _ => request_jobs(ci, run),
                }
            }
            Node::Job(_) | Node::More | Node::Less => {}
            Node::Step { .. } => request_visible_logs(ci),
        }
    });
}

pub fn collapse(node: Node) {
    CI.with_borrow_mut(|ci| {
        ci.expanded.remove(&node);
    });
}

pub fn is_expanded(node: Node) -> bool {
    CI.with_borrow(|ci| ci.expanded.contains(&node))
}

/// 関連の行で、カーソルのbyte位置`col`が指すPR・Issue。
pub fn link_at(run: u64, col: usize) -> Option<Link> {
    CI.with_borrow(|ci| match ci.links.get(&run) {
        Some(Fetch::Loaded(links)) => model::link_at(links, col),
        _ => None,
    })
}

/// 全branch・今のbranch・mainを順に切り替える。
pub fn cycle_target() {
    let cwd = CI.with_borrow_mut(|ci| {
        ci.target = ci.target.next();
        ci.runs = None;
        reset_older(ci);
        ci.cwd.clone()
    });
    refresh(cwd);
}

/// jobのログ全文を返す。未取得なら取得を始め、届いたら開く。
pub fn full_log(job: u64, step: Option<u64>) -> Option<(Vec<String>, usize)> {
    CI.with_borrow_mut(|ci| {
        if let Some(Fetch::Loaded(log)) = ci.logs.get(&job) {
            let offset = step.and_then(|s| log.offsets.get(&s).copied()).unwrap_or(0);
            return Some((log.lines.clone(), offset));
        }
        if find_job(ci, job).is_some_and(|j| j.state().is_active()) {
            return None;
        }
        if matches!(ci.logs.get(&job), Some(Fetch::Failed(_))) {
            ci.logs.remove(&job);
        }
        ci.pending_open = Some((job, step));
        request_log(ci, job);
        None
    })
}

/// 最後に取得したREST APIの残り回数と上限。
pub fn rate() -> Option<(u64, u64)> {
    CI.with_borrow(|ci| ci.rate)
}
