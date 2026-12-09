//! `:Harness`: エージェントのセッションを一覧し、`:terminal`で起動・切り替える専用buffer。
//! tmuxなどの外部ツールには依存せず、Neovimの標準機能だけで動く。

mod agents;
mod ci;
mod comment;
mod diff;
mod discussions;
mod git;
mod github;
mod issues;
mod notifications;
mod prs;
mod sessions;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;

use agents::{AGENTS, LineAction, Session, SessionState};
use ci::model::CiLine;
use discussions::model::DiscussionLine;
use git::model::GitLine;
use issues::model::IssueLine;
use notifications::model::{NotificationLine, Target};
use nvim_oxi::api::opts::{CreateCommandOpts, ExecOpts, OptionOpts, SetKeymapOpts};
use nvim_oxi::api::types::Mode;
use nvim_oxi::api::{self, Buffer, Window};
use nvim_oxi::{Array, Result};
use prs::model::PrLine;

const BUFFER_NAME: &str = "harness://agents";

/// 行ごとの操作。
#[derive(Debug, Clone)]
enum Action {
    /// 開閉できる欄の見出し。
    Panel(Panel),
    Agent(LineAction),
    Ci(CiLine),
    Pr(PrLine),
    Issue(IssueLine),
    Notification(NotificationLine),
    Discussion(DiscussionLine),
    Git(GitLine),
    /// Sessions欄の行。`buf`があれば移動し、なければ`resume`で再開する。
    Session {
        buf: Option<i32>,
        resume: Option<(Vec<String>, PathBuf)>,
    },
}

struct State {
    buf: Buffer,
    actions: Vec<Option<Action>>,
}

/// CIの下に並べる、見出しの`<CR>`で開閉できる欄。並び順はこの順。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Panel {
    Sessions,
    Git,
    Agents,
    Prs,
    Issues,
    Discussions,
    Notifications,
}

thread_local! {
    /// 開いている欄。最初はSessionsだけを開き、他は見出しの要約だけを出す。
    static OPEN: RefCell<HashSet<Panel>> = RefCell::new(HashSet::from([Panel::Sessions]));
}

fn is_open(panel: Panel) -> bool {
    OPEN.with_borrow(|open| open.contains(&panel))
}

fn set_open(panel: Panel, open: bool) {
    OPEN.with_borrow_mut(|set| {
        if open {
            set.insert(panel);
        } else {
            set.remove(&panel);
        }
    });
}

/// 欄を足す。`body`の1行目を開閉の見出しに置き換え、閉じていれば見出しに`summary`を付けて
/// 本文を省く。
fn push_panel(
    lines: &mut Vec<String>,
    actions: &mut Vec<Option<Action>>,
    panel: Panel,
    body: Vec<(String, Option<Action>)>,
    summary: &str,
) {
    let open = is_open(panel);
    let mut rows = body.into_iter();
    let title = rows.next().map(|(text, _)| text).unwrap_or_default();
    let arrow = if open { "▾" } else { "▸" };
    let mut header = format!("{arrow} {title}");
    if !open && !summary.is_empty() {
        header.push_str(&format!("  {summary}"));
    }
    lines.push(header);
    actions.push(Some(Action::Panel(panel)));
    if open {
        for (text, action) in rows {
            lines.push(text);
            actions.push(action);
        }
    }
}

const HELP: &str = "<CR> 開閉・開く・diff  l 開く  h 閉じる  e ファイルを開く  o ログ全文  m 対象切替（CI・ログ・通知）  x 通知を既読  a 全ディレクトリ切替  n 新規セッション  r 更新  q 閉じる";

/// CI一覧のStatus列と列見出しの色。syntaxはbuffer-localのため、ハーネスを開くたびに設定し直す。
/// 他の欄にも同じ記号があるため、記号と状態名の組だけに色を付ける。
const CI_SYNTAX: &str = "syntax clear\n\
     syntax match HarnessCiSuccess /✓ 成功/\n\
     syntax match HarnessCiFailure /✗ 失敗/\n\
     syntax match HarnessCiCancelled /⊘ キャンセル/\n\
     syntax match HarnessCiRunning /● 実行中/\n\
     syntax match HarnessCiQueued /◌ 保留/\n\
     syntax match HarnessCiColumns /^  Status  .*Duration$/\n\
     syntax match HarnessCiSeparator /^  ╌\\+$/\n\
     highlight default link HarnessCiSuccess DiagnosticOk\n\
     highlight default link HarnessCiFailure DiagnosticError\n\
     highlight default link HarnessCiCancelled Comment\n\
     highlight default link HarnessCiRunning DiagnosticWarn\n\
     highlight default link HarnessCiQueued DiagnosticHint\n\
     highlight default link HarnessCiColumns Title\n\
     highlight default link HarnessCiSeparator NonText";

/// エージェントのterminalに付けるwinbar。描画のたびにRust側の`harness_winbar`を呼ぶ。
const WINBAR: &str = "%{%v:lua.require'nvim_config'.harness_winbar()%}";

const HOOKS: ci::Hooks = ci::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    open_log: |job, lines, offset| report(open_log(job, lines, offset)),
};

const PR_HOOKS: prs::Hooks = prs::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    open_detail: |view| report(open_pr(view)),
    open_diff: |number, diff| report(open_pr_diff(number, diff)),
    error: |err| api::err_writeln(&format!("Harness: {err}")),
};

const ISSUE_HOOKS: issues::Hooks = issues::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    open_detail: |number, lines| report(open_issue(number, lines)),
    error: |err| api::err_writeln(&format!("Harness: {err}")),
};

const DISCUSSION_HOOKS: discussions::Hooks = discussions::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    open_detail: |number, lines| report(open_discussion(number, lines)),
    error: |err| api::err_writeln(&format!("Harness: {err}")),
};

const NOTIFICATION_HOOKS: notifications::Hooks = notifications::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    error: |err| api::err_writeln(&format!("Harness: {err}")),
};

const COMMENT_HOOKS: comment::Hooks = comment::Hooks {
    posted: |kind, number| {
        report(match kind {
            comment::Kind::Pr => {
                prs::forget(number);
                show_pr(number)
            }
            comment::Kind::Issue => {
                issues::forget(number);
                show_issue(number)
            }
        })
    },
};

const GIT_HOOKS: git::Hooks = git::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    cwd: || cwd().ok(),
};

const SESSION_HOOKS: sessions::Hooks = sessions::Hooks {
    active: || harness_visible() || winbar_visible(),
    redraw: || {
        report(render());
        report(exec("redrawstatus!"));
    },
    cwd: || cwd().ok(),
};

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn setup() -> Result<()> {
    let command_opts = CreateCommandOpts::builder()
        .desc("エージェント用ハーネスを開く")
        .build();
    api::create_user_command("Harness", |_| open(), &command_opts)?;

    // Neovim 0.12で`nvim_create_autocmd`の引数構造体に`buf`が追加され、nvim-oxi 0.6の
    // `CreateAutocmdOpts`と配置が一致しない（呼ぶとNeovimが異常終了する）。そのため
    // autocmdはVimscriptで登録し、モジュールが公開する`harness_refresh`を呼ぶ。
    // buffer名やjob状態が確定してから描画するため、`vim.schedule`で次のevent loopへ回す。
    exec(
        "augroup Harness\n\
         autocmd!\n\
         autocmd TermOpen,TermClose,BufWipeout * lua vim.schedule(require('nvim_config').harness_refresh)\n\
         autocmd TermOpen,BufWinEnter * lua require('nvim_config').harness_winbar_attach()\n\
         augroup END",
    )
}

/// コメントを書くbufferの`:w`から呼ばれる。
pub fn post_comment(buf: i64) {
    if let Ok(buf) = i32::try_from(buf) {
        report(comment::post(buf));
    }
}

/// 詳細tabの`c`で、そのPR・Issueへのコメントを書くbufferを開く。
fn map_comment(buf: &mut Buffer, kind: comment::Kind, number: u64) -> Result<()> {
    let opts = SetKeymapOpts::builder()
        .noremap(true)
        .silent(true)
        .nowait(true)
        .callback(move |()| {
            if let Ok(dir) = cwd() {
                report(comment::open(kind, number, dir));
            }
        })
        .build();
    buf.set_keymap(Mode::Normal, "c", "", &opts)?;
    Ok(())
}

/// autocmdから呼ばれる再描画。ハーネスが未作成なら何もしない。
pub fn refresh() {
    report(render());
}

/// 失敗をメッセージとして表示し、autocmdやkeymapからの呼び出しを止めない。
fn report(result: Result<()>) {
    if let Err(err) = result {
        api::err_writeln(&format!("Harness: {err}"));
    }
}

fn exec(cmd: &str) -> Result<()> {
    api::exec2(cmd, &ExecOpts::builder().build())?;
    Ok(())
}

fn harness_buffer() -> Option<Buffer> {
    STATE.with_borrow(|state| {
        state
            .as_ref()
            .map(|s| s.buf.clone())
            .filter(Buffer::is_valid)
    })
}

fn cwd() -> Result<PathBuf> {
    Ok(PathBuf::from(api::call_function::<_, String>(
        "getcwd",
        Array::new(),
    )?))
}

fn harness_visible() -> bool {
    harness_buffer().is_some_and(|buf| {
        api::call_function::<_, i64>("bufwinid", (buf.handle(),)).is_ok_and(|win| win != -1)
    })
}

fn open() -> Result<()> {
    let buf = match harness_buffer() {
        Some(buf) => buf,
        None => create_buffer()?,
    };
    api::set_current_buf(&buf)?;
    exec("setlocal nonumber norelativenumber signcolumn=no cursorline nowrap")?;
    exec(CI_SYNTAX)?;
    ci::init(HOOKS)?;
    prs::init(PR_HOOKS)?;
    issues::init(ISSUE_HOOKS)?;
    comment::init(COMMENT_HOOKS)?;
    discussions::init(DISCUSSION_HOOKS)?;
    notifications::init(NOTIFICATION_HOOKS)?;
    git::init(GIT_HOOKS)?;
    sessions::init(SESSION_HOOKS)?;
    ci::refresh_if_stale(cwd()?, 10);
    prs::refresh(cwd()?);
    issues::refresh(cwd()?);
    discussions::refresh(cwd()?);
    notifications::refresh(cwd()?);
    git::refresh(cwd()?);
    sessions::refresh(cwd()?);
    render()
}

/// `r`: Agents欄を描き直し、CIを取り直す。
fn refresh_all() -> Result<()> {
    ci::refresh(cwd()?);
    prs::refresh(cwd()?);
    issues::refresh(cwd()?);
    discussions::refresh(cwd()?);
    notifications::refresh(cwd()?);
    git::refresh(cwd()?);
    sessions::refresh(cwd()?);
    render()
}

fn create_buffer() -> Result<Buffer> {
    let mut buf = api::create_buf(false, true)?;
    buf.set_name(BUFFER_NAME)?;
    let opts = OptionOpts::builder().buffer(buf.clone()).build();
    api::set_option_value("bufhidden", "hide", &opts)?;
    api::set_option_value("swapfile", false, &opts)?;
    api::set_option_value("modifiable", false, &opts)?;
    api::set_option_value("filetype", "harness", &opts)?;

    let keymap_opts = |callback: fn() -> Result<()>| {
        SetKeymapOpts::builder()
            .noremap(true)
            .silent(true)
            .nowait(true)
            .callback(move |()| report(callback()))
            .build()
    };
    buf.set_keymap(Mode::Normal, "<CR>", "", &keymap_opts(activate))?;
    buf.set_keymap(Mode::Normal, "l", "", &keymap_opts(expand))?;
    buf.set_keymap(Mode::Normal, "h", "", &keymap_opts(collapse))?;
    buf.set_keymap(Mode::Normal, "o", "", &keymap_opts(open_full_log))?;
    buf.set_keymap(Mode::Normal, "e", "", &keymap_opts(edit_file))?;
    buf.set_keymap(Mode::Normal, "m", "", &keymap_opts(toggle_target))?;
    buf.set_keymap(Mode::Normal, "x", "", &keymap_opts(mark_read))?;
    buf.set_keymap(Mode::Normal, "a", "", &keymap_opts(toggle_all_sessions))?;
    buf.set_keymap(Mode::Normal, "n", "", &keymap_opts(start_new))?;
    buf.set_keymap(Mode::Normal, "r", "", &keymap_opts(refresh_all))?;
    buf.set_keymap(Mode::Normal, "q", "", &keymap_opts(close))?;

    STATE.with_borrow_mut(|state| {
        *state = Some(State {
            buf: buf.clone(),
            actions: Vec::new(),
        })
    });
    Ok(buf)
}

/// 開いているbufferからエージェントのターミナルを集める。
fn sessions() -> Result<Vec<Session>> {
    let mut found = Vec::new();
    for buf in api::list_bufs() {
        let opts = OptionOpts::builder().buffer(buf.clone()).build();
        if api::get_option_value::<String>("buftype", &opts)? != "terminal" {
            continue;
        }
        let name = buf.get_name()?;
        let Some(agent) =
            agents::terminal_command(&name.to_string_lossy()).and_then(agents::agent_index)
        else {
            continue;
        };
        found.push(Session {
            agent,
            buf: buf.handle(),
            state: job_state(&buf),
        });
    }
    Ok(found)
}

fn job_state(buf: &Buffer) -> SessionState {
    let Ok(job) = buf.get_var::<i64>("terminal_job_id") else {
        return SessionState::Exited;
    };
    // jobwait()はtimeout 0で実行中のjobに-1を返す。
    match api::call_function::<_, Vec<i64>>("jobwait", (Array::from_iter([job]), 0)) {
        Ok(status) if status.first() == Some(&-1) => SessionState::Running,
        _ => SessionState::Exited,
    }
}

fn render() -> Result<()> {
    let Some(mut buf) = harness_buffer() else {
        return Ok(());
    };
    let cwd = api::call_function::<_, String>("getcwd", Array::new())?;
    let cwd = api::call_function::<_, String>("fnamemodify", (cwd, ":~"))?;

    // 欄の境目が一目で分かるよう、各欄の見出しの上に罫線を引く。
    let rule = "─".repeat(rule_width(&buf));
    let mut lines = vec![format!("Harness  {cwd}")];
    let mut actions: Vec<Option<Action>> = vec![None];
    let separate = |lines: &mut Vec<String>, actions: &mut Vec<Option<Action>>| {
        lines.push(rule.clone());
        actions.push(None);
    };

    // CIは常に開いて一番上に出す。
    separate(&mut lines, &mut actions);
    for (text, line) in ci::lines() {
        lines.push(text);
        actions.push(Some(Action::Ci(line)));
    }

    separate(&mut lines, &mut actions);
    let (session_lines, session_actions) = session_section()?;
    let count = session_actions
        .iter()
        .filter(|a| matches!(a, Some(Action::Session { .. })))
        .count();
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Sessions,
        session_lines.into_iter().zip(session_actions).collect(),
        &format!("{count}件"),
    );

    separate(&mut lines, &mut actions);
    let changes = git::change_count().map_or(String::new(), |n| format!("変更 {n}件"));
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Git,
        git::lines()
            .into_iter()
            .map(|(text, line)| (text, Some(Action::Git(line))))
            .collect(),
        &changes,
    );

    separate(&mut lines, &mut actions);
    let sessions = sessions()?;
    let (agent_lines, agent_actions) = agents::render(&sessions);
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Agents,
        agent_lines
            .into_iter()
            .zip(agent_actions.into_iter().map(|a| a.map(Action::Agent)))
            .collect(),
        &agents::summary(&sessions),
    );

    separate(&mut lines, &mut actions);
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Prs,
        prs::lines()
            .into_iter()
            .map(|(text, line)| (text, Some(Action::Pr(line))))
            .collect(),
        "",
    );

    separate(&mut lines, &mut actions);
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Issues,
        issues::lines()
            .into_iter()
            .map(|(text, line)| (text, Some(Action::Issue(line))))
            .collect(),
        "",
    );

    separate(&mut lines, &mut actions);
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Discussions,
        discussions::lines()
            .into_iter()
            .map(|(text, line)| (text, Some(Action::Discussion(line))))
            .collect(),
        "",
    );

    separate(&mut lines, &mut actions);
    push_panel(
        &mut lines,
        &mut actions,
        Panel::Notifications,
        notifications::lines()
            .into_iter()
            .map(|(text, line)| (text, Some(Action::Notification(line))))
            .collect(),
        "",
    );
    separate(&mut lines, &mut actions);
    lines.push(HELP.to_string());
    actions.push(None);

    let opts = OptionOpts::builder().buffer(buf.clone()).build();
    api::set_option_value("modifiable", true, &opts)?;
    let written = buf.set_lines(.., true, lines);
    api::set_option_value("modifiable", false, &opts)?;
    written?;

    STATE.with_borrow_mut(|state| {
        if let Some(state) = state.as_mut() {
            state.actions = actions;
        }
    });
    Ok(())
}

/// 罫線の長さ。ハーネスを表示しているwindowの幅に合わせ、非表示なら既定値を使う。
fn rule_width(buf: &Buffer) -> usize {
    const DEFAULT: usize = 60;
    let win = api::call_function::<_, i64>("bufwinid", (buf.handle(),)).unwrap_or(-1);
    if win == -1 {
        return DEFAULT;
    }
    api::call_function::<_, i64>("winwidth", (win,))
        .ok()
        .and_then(|width| usize::try_from(width).ok())
        .filter(|width| *width > 0)
        .unwrap_or(DEFAULT)
}

/// terminal jobのpidからbuffer番号への対応。
fn terminal_jobs() -> Vec<(u32, i32)> {
    api::list_bufs()
        .filter_map(|buf| {
            let pid = buf.get_var::<i64>("terminal_job_pid").ok()?;
            Some((u32::try_from(pid).ok()?, buf.handle()))
        })
        .collect()
}

fn session_section() -> Result<(Vec<String>, Vec<Option<Action>>)> {
    let (all, rows) = sessions::snapshot();
    let scope = if all {
        "全ディレクトリ（a でこのリポジトリ）"
    } else {
        "このリポジトリ（a で全ディレクトリ）"
    };
    let mut lines = vec![format!("Sessions  {scope}")];
    let mut actions = vec![None];
    let Some(rows) = rows else {
        lines.push("  取得中…".to_string());
        actions.push(None);
        return Ok((lines, actions));
    };
    if rows.is_empty() {
        lines.push("  直近24時間のセッションはありません".to_string());
        actions.push(None);
    }
    let jobs = terminal_jobs();
    let home = sessions::home();
    let now = ci::now();
    for row in &rows {
        let buf = jobs
            .iter()
            .find(|(pid, _)| row.matches_job(*pid))
            .map(|(_, buf)| *buf);
        lines.push(sessions::model::row_text(row, buf, now, home.as_deref()));
        actions.push(Some(Action::Session {
            buf,
            resume: (!row.is_live())
                .then(|| row.resume_command().map(|cmd| (cmd, row.cwd.clone())))
                .flatten(),
        }));
    }
    Ok((lines, actions))
}

fn toggle_all_sessions() -> Result<()> {
    sessions::toggle_all();
    render()
}

/// 終了したセッションを、そのディレクトリで右側のsplitに再開する。
/// `:terminal`はコマンド中の`%`などを展開するため、`jobstart`に引数の配列で渡す。
fn resume(command: &[String], dir: &std::path::Path) -> Result<()> {
    exec("rightbelow vsplit")?;
    exec("enew")?;
    let opts = nvim_oxi::Dictionary::from_iter([
        ("term", nvim_oxi::Object::from(true)),
        (
            "cwd",
            nvim_oxi::Object::from(dir.to_string_lossy().as_ref()),
        ),
    ]);
    let command = Array::from_iter(command.iter().map(String::as_str));
    api::call_function::<_, i64>("jobstart", (command, opts))?;
    exec("startinsert")
}

fn winbar_visible() -> bool {
    api::get_current_tabpage()
        .list_wins()
        .is_ok_and(|mut wins| wins.any(|w| w.get_var::<i64>("harness_winbar").is_ok()))
}

/// bufferがエージェントのterminalなら、そのエージェント名を返す。
fn terminal_agent(buf: &Buffer) -> Option<&'static str> {
    let opts = OptionOpts::builder().buffer(buf.clone()).build();
    if api::get_option_value::<String>("buftype", &opts).ok()? != "terminal" {
        return None;
    }
    let name = buf.get_name().ok()?;
    let agent = agents::terminal_command(&name.to_string_lossy()).and_then(agents::agent_index)?;
    Some(AGENTS[agent].name)
}

/// 今のwindowがエージェントのterminalならwinbarを付け、そうでなければ外す。
pub fn winbar_attach() {
    let mut win = api::get_current_win();
    let Ok(buf) = win.get_buf() else {
        return;
    };
    if terminal_agent(&buf).is_some() {
        let _ = win.set_var("harness_winbar", 1);
        let opts = OptionOpts::builder()
            .scope(nvim_oxi::api::opts::OptionScope::Local)
            .build();
        report(api::set_option_value("winbar", WINBAR, &opts).map_err(Into::into));
        report(sessions::init(SESSION_HOOKS));
        if let Ok(dir) = cwd() {
            sessions::refresh(dir);
        }
    } else if win.get_var::<i64>("harness_winbar").is_ok() {
        let _ = win.del_var("harness_winbar");
        let opts = OptionOpts::builder()
            .scope(nvim_oxi::api::opts::OptionScope::Local)
            .build();
        report(api::set_option_value("winbar", "", &opts).map_err(Into::into));
    }
}

/// winbarの文字列。statuslineの評価中に呼ばれるため、保持している情報だけで組み立てる。
/// `%{}`はwinbarを持つwindowを現在のwindowとして評価されるため、現在のbufferを見る
/// （`g:statusline_winid`は`%!`形式のときだけ設定される）。
pub fn winbar() -> String {
    let buf = api::get_current_buf();
    let Some(agent) = terminal_agent(&buf) else {
        return String::new();
    };
    let row = buf
        .get_var::<i64>("terminal_job_pid")
        .ok()
        .and_then(|pid| u32::try_from(pid).ok())
        .and_then(sessions::row_for_job);
    sessions::model::winbar_text(agent, row.as_ref(), sessions::home().as_deref())
}

fn action_under_cursor() -> Result<Option<Action>> {
    let (line, _) = api::get_current_win().get_cursor()?;
    Ok(STATE.with_borrow(|state| {
        state
            .as_ref()
            .and_then(|s| s.actions.get(line.saturating_sub(1)).cloned().flatten())
    }))
}

fn activate() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Panel(panel)) => {
            set_open(panel, !is_open(panel));
            render()
        }
        Some(Action::Agent(LineAction::Open { buf, .. })) => focus_buffer(Buffer::from(buf)),
        Some(Action::Agent(LineAction::Start { agent })) => start(agent),
        Some(Action::Ci(CiLine {
            node: Some(node), ..
        })) => {
            if ci::is_expanded(node) {
                ci::collapse(node);
            } else {
                ci::expand(node);
            }
            render()
        }
        Some(Action::Pr(PrLine {
            number: Some(number),
        })) => show_pr(number),
        Some(Action::Issue(IssueLine {
            number: Some(number),
        })) => show_issue(number),
        Some(Action::Discussion(DiscussionLine {
            number: Some(number),
        })) => show_discussion(number),
        Some(Action::Notification(line)) if line.thread.is_some() => open_notification(&line),
        Some(Action::Git(GitLine {
            section: Some(section),
            ..
        })) => {
            git::toggle(section);
            render()
        }
        Some(Action::Git(GitLine {
            load_more: true, ..
        })) => {
            git::load_more();
            render()
        }
        Some(Action::Git(GitLine {
            file: Some(file),
            change: Some(change),
            ..
        })) => diff::show_change(&file, &change),
        Some(Action::Git(GitLine {
            commit: Some(sha), ..
        })) => diff::show_commit(&cwd()?, &sha),
        Some(Action::Session { buf: Some(buf), .. }) => focus_buffer(Buffer::from(buf)),
        Some(Action::Session {
            resume: Some((command, dir)),
            ..
        }) => resume(&command, &dir),
        Some(Action::Session { .. }) => {
            api::out_write("Harness: Neovimの外で起動中か、再開できないセッションです\n");
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `e`: 変更のファイルをハーネスの右側に開く。
fn edit_file() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Git(GitLine {
            file: Some(path), ..
        })) => open_file(&path),
        _ => Ok(()),
    }
}

/// ファイルをハーネスの右側に開く。
fn open_file(path: &std::path::Path) -> Result<()> {
    let escaped =
        api::call_function::<_, String>("fnameescape", (path.to_string_lossy().as_ref(),))?;
    exec("rightbelow vsplit")?;
    exec(&format!("edit {escaped}"))
}

fn expand() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Panel(panel)) => set_open(panel, true),
        Some(Action::Pr(PrLine {
            number: Some(number),
        })) => return show_pr(number),
        Some(Action::Issue(IssueLine {
            number: Some(number),
        })) => return show_issue(number),
        Some(Action::Ci(CiLine {
            node: Some(node), ..
        })) => ci::expand(node),
        Some(Action::Git(GitLine {
            section: Some(section),
            ..
        })) => git::expand(section),
        Some(Action::Git(GitLine {
            load_more: true, ..
        })) => git::load_more(),
        _ => return Ok(()),
    }
    render()
}

/// 開いているnodeを畳む。閉じたnodeや子の行では親を畳み、カーソルを親へ移す。
fn collapse() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Panel(panel)) => {
            set_open(panel, false);
            render()
        }
        Some(Action::Session { .. }) => close_panel(Panel::Sessions),
        Some(Action::Agent(_)) => close_panel(Panel::Agents),
        Some(Action::Pr(_)) => close_panel(Panel::Prs),
        Some(Action::Issue(_)) => close_panel(Panel::Issues),
        Some(Action::Discussion(_)) => close_panel(Panel::Discussions),
        Some(Action::Notification(_)) => close_panel(Panel::Notifications),
        Some(Action::Ci(line)) => {
            if let Some(node) = line.node.filter(|n| ci::is_expanded(*n)) {
                ci::collapse(node);
                return render();
            }
            let Some(parent) = line.parent else {
                return Ok(());
            };
            ci::collapse(parent);
            render()?;
            move_cursor_where(
                |a| matches!(a, Action::Ci(CiLine { node: Some(n), .. }) if *n == parent),
            )
        }
        Some(Action::Git(line)) => {
            if let Some(section) = line.section.filter(|s| git::is_expanded(*s)) {
                git::collapse(section);
                return render();
            }
            let Some(parent) = line.parent else {
                return close_panel(Panel::Git);
            };
            git::collapse(parent);
            render()?;
            move_cursor_where(
                |a| matches!(a, Action::Git(GitLine { section: Some(s), .. }) if *s == parent),
            )
        }
        _ => Ok(()),
    }
}

/// 欄を閉じ、カーソルをその見出しへ移す。
fn close_panel(panel: Panel) -> Result<()> {
    set_open(panel, false);
    render()?;
    move_cursor_where(|a| matches!(a, Action::Panel(p) if *p == panel))
}

/// 条件に合う最初の行へカーソルを移す。
fn move_cursor_where(found: impl Fn(&Action) -> bool) -> Result<()> {
    let row = STATE.with_borrow(|state| {
        state.as_ref().and_then(|s| {
            s.actions
                .iter()
                .position(|a| a.as_ref().is_some_and(&found))
        })
    });
    if let Some(row) = row {
        api::get_current_win().set_cursor(row + 1, 0)?;
    }
    Ok(())
}

fn open_full_log() -> Result<()> {
    let Some(Action::Ci(CiLine {
        job: Some(job),
        step,
        ..
    })) = action_under_cursor()?
    else {
        return Ok(());
    };
    match ci::full_log(job, step) {
        Some((lines, offset)) => open_log(job, lines, offset),
        None => {
            api::out_write("Harness: ログを取得中です（実行中のjobは完了後に取得できます）\n");
            render()
        }
    }
}

/// PRの詳細を開く。未取得なら取得を始め、届いたら`open_pr`で開く。
fn show_pr(number: u64) -> Result<()> {
    match prs::open(number) {
        Some(view) => open_pr(view),
        None => render(),
    }
}

/// PRの詳細をmarkdownとして新しいtabに開く。ファイルの行と「## ファイル」の行では、
/// `<CR>`でdiffを作り始める。
fn open_pr(view: prs::model::DetailView) -> Result<()> {
    let number = view.source.number;
    let mut buf = diff::show_text(
        &format!("harness://pr/{number}"),
        view.lines.clone(),
        "markdown",
    )?;
    let opts = SetKeymapOpts::builder()
        .noremap(true)
        .silent(true)
        .nowait(true)
        .callback(move |()| {
            let Ok((line, _)) = api::get_current_win().get_cursor() else {
                return;
            };
            let Some(target) = view.target_at(line.saturating_sub(1)) else {
                return;
            };
            api::out_write(format!("Harness: PR #{number} のdiffを作成中…\n"));
            prs::request_diff(view.source.clone(), target.clone());
        })
        .build();
    buf.set_keymap(Mode::Normal, "<CR>", "", &opts)?;
    map_comment(&mut buf, comment::Kind::Pr, number)
}

/// Issueの詳細を開く。未取得なら取得を始め、届いたら`open_issue`で開く。
fn show_issue(number: u64) -> Result<()> {
    match issues::open(number) {
        Some(lines) => open_issue(number, lines),
        None => render(),
    }
}

/// Issueの詳細をmarkdownとして新しいtabに開く。
fn open_issue(number: u64, lines: Vec<String>) -> Result<()> {
    let mut buf = diff::show_text(&format!("harness://issue/{number}"), lines, "markdown")?;
    map_comment(&mut buf, comment::Kind::Issue, number)
}

/// 取得したPRのdiffを新しいtabに開く。
fn open_pr_diff(number: u64, diff: prs::Diff) -> Result<()> {
    match diff {
        prs::Diff::Patch(lines) => {
            diff::show_text(&format!("harness://pr/{number}/patch"), lines, "git").map(|_| ())
        }
        prs::Diff::File(pair) => diff::show_pair(
            &format!("harness://pr/{number}"),
            diff::Pane {
                label: "base",
                path: &pair.old_path,
                lines: pair.before,
            },
            diff::Pane {
                label: "head",
                path: &pair.path,
                lines: pair.after,
            },
        ),
    }
}

/// ログ全文を読み取り専用bufferで右側に開き、stepの先頭へ移動する。
fn open_log(job: u64, lines: Vec<String>, offset: usize) -> Result<()> {
    let name = format!("harness://log/{job}");
    let existing = api::call_function::<_, i64>("bufnr", (name.as_str(),))?;
    let mut buf = if existing > 0 {
        Buffer::from(existing as i32)
    } else {
        let mut buf = api::create_buf(false, true)?;
        buf.set_name(&name)?;
        buf
    };
    let opts = OptionOpts::builder().buffer(buf.clone()).build();
    api::set_option_value("modifiable", true, &opts)?;
    let written = buf.set_lines(.., true, lines);
    api::set_option_value("modifiable", false, &opts)?;
    written?;
    api::set_option_value("bufhidden", "wipe", &opts)?;

    exec("rightbelow vsplit")?;
    api::set_current_buf(&buf)?;
    exec("setlocal nowrap")?;
    api::get_current_win().set_cursor(offset + 1, 0)?;
    exec("normal! zt")
}

/// Discussionの詳細を開く。取得済みならすぐ開き、未取得なら届いたときに開く。
fn show_discussion(number: u64) -> Result<()> {
    match discussions::open(number) {
        Some(lines) => open_discussion(number, lines),
        None => render(),
    }
}

fn open_discussion(number: u64, lines: Vec<String>) -> Result<()> {
    diff::show_text(&format!("harness://discussion/{number}"), lines, "markdown").map(|_| ())
}

/// 通知の対象の詳細を開く。ハーネスを開いたリポジトリのPR・Issueだけ開ける。
fn open_notification(line: &NotificationLine) -> Result<()> {
    let here = notifications::repository();
    if line.repository.is_some() && line.repository != here {
        api::out_write(
            "Harness: このリポジトリ以外の通知です。そのリポジトリでハーネスを開くと詳細を読めます\n",
        );
        return Ok(());
    }
    match line.target {
        Some(Target::Pr(number)) => show_pr(number),
        Some(Target::Issue(number)) => show_issue(number),
        None => {
            api::out_write("Harness: この種類の通知は詳細を開けません\n");
            Ok(())
        }
    }
}

/// `x`: 通知の行なら既読にする。
fn mark_read() -> Result<()> {
    if let Some(Action::Notification(NotificationLine {
        thread: Some(thread),
        ..
    })) = action_under_cursor()?
    {
        notifications::mark_read(thread);
    }
    Ok(())
}

/// `m`: ログ欄の行ならログの対象、通知欄なら範囲、それ以外ならCIの対象を切り替える。
fn toggle_target() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Git(line)) if line.in_log() => git::cycle_log_target(),
        Some(Action::Notification(_) | Action::Panel(Panel::Notifications)) => {
            notifications::cycle_scope()
        }
        _ => ci::cycle_target(),
    }
    render()
}

fn start_new() -> Result<()> {
    match action_under_cursor()? {
        Some(Action::Agent(action)) => start(action.agent()),
        _ => Ok(()),
    }
}

/// ハーネスを残したまま、右側のsplitで`:terminal`を起動する。
fn start(agent: usize) -> Result<()> {
    exec("rightbelow vsplit")?;
    exec(&format!("terminal {}", AGENTS[agent].command))?;
    exec("startinsert")
}

/// 表示中のwindowがあればそこへ移り、なければ右側のsplitに開く。
fn focus_buffer(buf: Buffer) -> Result<()> {
    if !buf.is_valid() {
        return render();
    }
    let shown: Option<Window> = api::get_current_tabpage()
        .list_wins()?
        .find(|win| win.get_buf().is_ok_and(|b| b == buf));
    match shown {
        Some(win) => api::set_current_win(&win)?,
        None => {
            exec("rightbelow vsplit")?;
            api::set_current_buf(&buf)?;
        }
    }
    Ok(())
}

/// splitならwindowを閉じ、単独windowなら直前のbufferへ戻る。
fn close() -> Result<()> {
    if api::get_current_tabpage().list_wins()?.count() > 1 {
        return exec("close");
    }
    let alternate = api::call_function::<_, i64>("bufnr", ("#",))?;
    if alternate > 0 && Buffer::from(alternate as i32).is_valid() {
        exec("buffer #")
    } else {
        exec("enew")
    }
}
