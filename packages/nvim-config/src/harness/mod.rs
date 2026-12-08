//! `:Harness`: エージェントのセッションを一覧し、`:terminal`で起動・切り替える専用buffer。
//! tmuxなどの外部ツールには依存せず、Neovimの標準機能だけで動く。

mod agents;
mod ci;
mod git;

use std::cell::RefCell;
use std::path::PathBuf;

use agents::{AGENTS, LineAction, Session, SessionState};
use ci::model::CiLine;
use git::model::GitLine;
use nvim_oxi::api::opts::{CreateCommandOpts, ExecOpts, OptionOpts, SetKeymapOpts};
use nvim_oxi::api::types::Mode;
use nvim_oxi::api::{self, Buffer, Window};
use nvim_oxi::{Array, Result};

const BUFFER_NAME: &str = "harness://agents";

/// 行ごとの操作。
#[derive(Debug, Clone)]
enum Action {
    Agent(LineAction),
    Ci(CiLine),
    Git(GitLine),
}

struct State {
    buf: Buffer,
    actions: Vec<Option<Action>>,
}

const HELP: &str =
    "<CR>/l 開く  h 閉じる  o ログ全文  m main切替  n 新規セッション  r 更新  q 閉じる";

const HOOKS: ci::Hooks = ci::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
    open_log: |job, lines, offset| report(open_log(job, lines, offset)),
};

const GIT_HOOKS: git::Hooks = git::Hooks {
    visible: harness_visible,
    redraw: || report(render()),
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
         augroup END",
    )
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
    ci::init(HOOKS)?;
    git::init(GIT_HOOKS)?;
    ci::refresh_if_stale(cwd()?, 10);
    git::refresh(cwd()?);
    render()
}

/// `r`: Agents欄を描き直し、CIを取り直す。
fn refresh_all() -> Result<()> {
    ci::refresh(cwd()?);
    git::refresh(cwd()?);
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
    buf.set_keymap(Mode::Normal, "m", "", &keymap_opts(toggle_target))?;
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

    let mut lines = vec![format!("Harness  {cwd}"), String::new()];
    let mut actions: Vec<Option<Action>> = vec![None, None];
    for (text, line) in ci::lines() {
        lines.push(text);
        actions.push(Some(Action::Ci(line)));
    }
    lines.push(String::new());
    actions.push(None);
    for (text, line) in git::lines() {
        lines.push(text);
        actions.push(Some(Action::Git(line)));
    }
    let (agent_lines, agent_actions) = agents::render(&sessions()?);
    lines.push(String::new());
    actions.push(None);
    lines.extend(agent_lines);
    actions.extend(agent_actions.into_iter().map(|a| a.map(Action::Agent)));
    lines.extend([String::new(), HELP.to_string()]);
    actions.extend([None, None]);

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
        Some(Action::Git(GitLine {
            section: Some(section),
            ..
        })) => {
            git::toggle(section);
            render()
        }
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
        Some(Action::Ci(CiLine {
            node: Some(node), ..
        })) => ci::expand(node),
        Some(Action::Git(GitLine {
            section: Some(section),
            ..
        })) => git::expand(section),
        _ => return Ok(()),
    }
    render()
}

/// 開いているnodeを畳む。閉じたnodeや子の行では親を畳み、カーソルを親へ移す。
fn collapse() -> Result<()> {
    match action_under_cursor()? {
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
                return Ok(());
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

fn toggle_target() -> Result<()> {
    ci::toggle_target();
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
