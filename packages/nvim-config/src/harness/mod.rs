//! `:Harness`: エージェントのセッションを一覧し、`:terminal`で起動・切り替える専用buffer。
//! tmuxなどの外部ツールには依存せず、Neovimの標準機能だけで動く。

mod agents;

use std::cell::RefCell;

use agents::{AGENTS, LineAction, Session, SessionState};
use nvim_oxi::api::opts::{CreateCommandOpts, ExecOpts, OptionOpts, SetKeymapOpts};
use nvim_oxi::api::types::Mode;
use nvim_oxi::api::{self, Buffer, Window};
use nvim_oxi::{Array, Result};

const BUFFER_NAME: &str = "harness://agents";

struct State {
    buf: Buffer,
    actions: Vec<Option<LineAction>>,
}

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

fn open() -> Result<()> {
    let buf = match harness_buffer() {
        Some(buf) => buf,
        None => create_buffer()?,
    };
    api::set_current_buf(&buf)?;
    exec("setlocal nonumber norelativenumber signcolumn=no cursorline nowrap")?;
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
    buf.set_keymap(Mode::Normal, "n", "", &keymap_opts(start_new))?;
    buf.set_keymap(Mode::Normal, "r", "", &keymap_opts(render))?;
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
    let (lines, actions) = agents::render(&cwd, &sessions()?);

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

fn action_under_cursor() -> Result<Option<LineAction>> {
    let (line, _) = api::get_current_win().get_cursor()?;
    Ok(STATE.with_borrow(|state| {
        state
            .as_ref()
            .and_then(|s| s.actions.get(line.saturating_sub(1)).copied().flatten())
    }))
}

fn activate() -> Result<()> {
    match action_under_cursor()? {
        Some(LineAction::Open { buf, .. }) => focus_buffer(Buffer::from(buf)),
        Some(LineAction::Start { agent }) => start(agent),
        None => Ok(()),
    }
}

fn start_new() -> Result<()> {
    match action_under_cursor()? {
        Some(action) => start(action.agent()),
        None => Ok(()),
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
