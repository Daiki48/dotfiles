//! `;sf`・`:Finder`: カレントディレクトリ以下のファイルをあいまい検索して開くファインダー。
//!
//! 入力欄と一覧の2つのfloatを開く。ファイルの列挙と絞り込みは別スレッドで行い、
//! 入力が変わるたびに前の絞り込みを打ち切る。描画するのは一覧に収まる件数だけ。

mod files;
mod matcher;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::nvim::{
    self, Buffer, Keymap, Result, Scope, Value, Window, api, call_function, create_namespace, dict,
    echo_err, exec, get_option, set_keymap, set_option, spawn,
};
use matcher::Ranked;

const NAMESPACE: &str = "nvim_config_finder";
const MATCH_HL: &str = "FinderMatch";
const FILETYPE: &str = "nvim_config_finder";
/// 入力欄の右端に件数を出すextmarkのid。
const STATUS_MARK: i64 = 1;

struct Session {
    id: u64,
    /// ファインダーを開く前のwindow。ファイルはここで開く。
    origin: Window,
    prompt_buf: Buffer,
    prompt_win: Window,
    list_buf: Buffer,
    list_win: Window,
    /// 一覧に描画できる行数。
    limit: usize,
    /// 列挙が終わるまでは`None`。
    items: Option<Arc<Vec<String>>>,
    /// 絞り込みの世代。入力のたびに進め、古い世代の処理は途中でやめる。
    generation: Arc<AtomicU64>,
    /// 一覧に表示している候補。
    shown: Vec<String>,
    selected: usize,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    static NEXT_ID: Cell<u64> = const { Cell::new(0) };
}

/// 開いていれば、その`Session`で`f`を呼ぶ。`f`の中ではNeovim APIを呼ばない
/// （autocmdから再び`SESSION`を借りないようにするため）。
fn with_session<R>(f: impl FnOnce(&mut Session) -> R) -> Option<R> {
    SESSION.with_borrow_mut(|session| session.as_mut().map(f))
}

fn report(result: Result<()>) {
    if let Err(err) = result {
        echo_err(&format!("Finder: {err}"));
    }
}

pub fn setup() -> Result<()> {
    let keymap = Keymap::new()
        .noremap()
        .silent()
        .desc("ファイルを探す")
        .callback(|| report(open()));
    set_keymap("n", ";sf", "", &keymap)?;
    nvim::create_user_command("Finder", dict([("nargs", 0.into())]), |_| open())
}

fn open() -> Result<()> {
    close();
    // colorschemeの`:hi clear`で消えるため、開くたびに定義する。既存の定義は上書きしない。
    api::<()>(
        "nvim_set_hl",
        [
            0.into(),
            MATCH_HL.into(),
            dict([("default", true.into()), ("link", "Special".into())]),
        ],
    )?;

    let origin = Window::current();
    let cwd = PathBuf::from(call_function::<String>("getcwd", [])?);
    let layout = Layout::new()?;

    let list_buf = scratch_buffer()?;
    let list_win = Window::open(list_buf, false, layout.list())?;
    set_option("cursorline", true, Scope::Win(list_win))?;
    set_option(
        "winhighlight",
        "Normal:NormalFloat,CursorLine:Visual",
        Scope::Win(list_win),
    )?;

    let prompt_buf = scratch_buffer()?;
    // 補完（blink.cmp）を入力欄で動かさない。
    prompt_buf.set_var("completion", false)?;
    let prompt_win = Window::open(prompt_buf, true, layout.prompt())?;

    let id = NEXT_ID.get() + 1;
    NEXT_ID.set(id);
    SESSION.set(Some(Session {
        id,
        origin,
        prompt_buf,
        prompt_win,
        list_buf,
        list_win,
        limit: layout.list_height,
        items: None,
        generation: Arc::new(AtomicU64::new(0)),
        shown: Vec::new(),
        selected: 0,
    }));

    let ready = (|| {
        set_prompt_keymaps(prompt_buf)?;
        prompt_buf.on(&["TextChangedI", "TextChanged"], refresh)?;
        // 一覧をクリックしたときなど、入力欄から離れたら閉じる。
        prompt_buf.on(&["WinLeave"], close)?;
        set_status(prompt_buf, "読み込み中…")?;
        exec("startinsert")
    })();
    if let Err(err) = ready {
        close();
        return Err(err);
    }

    let slot = Arc::new(Mutex::new(Vec::new()));
    let found = slot.clone();
    spawn(
        move || *lock(&found) = files::list(&cwd),
        move || {
            let items = Arc::new(std::mem::take(&mut *lock(&slot)));
            let current = with_session(|s| {
                if s.id == id {
                    s.items = Some(items);
                    true
                } else {
                    false
                }
            });
            if current == Some(true) {
                refresh();
            }
        },
    );
    Ok(())
}

/// 別スレッドがpanicしても、中身はそのまま使う。
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn scratch_buffer() -> Result<Buffer> {
    let buf = Buffer::create(false, true)?;
    set_option("bufhidden", "wipe", Scope::Buf(buf))?;
    set_option("filetype", FILETYPE, Scope::Buf(buf))?;
    Ok(buf)
}

/// 画面中央に、入力欄（1行）とその下の一覧を並べる。
struct Layout {
    row: i64,
    col: i64,
    width: i64,
    list_height: usize,
}

impl Layout {
    fn new() -> Result<Self> {
        let columns: i64 = get_option("columns", Scope::Default)?;
        let lines: i64 = get_option("lines", Scope::Default)?;
        let width = (columns * 4 / 5).clamp(20, 120).min(columns - 2).max(1);
        // 入力欄（枠を含め3行）と一覧の枠（2行）を除いた行数。
        let total = (lines * 7 / 10).max(8);
        let list_height = (total - 5).max(1);
        Ok(Self {
            row: ((lines - total) / 2).max(0),
            col: ((columns - width) / 2 - 1).max(0),
            width,
            list_height: usize::try_from(list_height).unwrap_or(1),
        })
    }

    fn prompt(&self) -> Value {
        dict([
            ("relative", "editor".into()),
            ("row", self.row.into()),
            ("col", self.col.into()),
            ("width", self.width.into()),
            ("height", 1.into()),
            ("style", "minimal".into()),
            ("border", "rounded".into()),
            ("title", " Files ".into()),
            ("title_pos", "center".into()),
        ])
    }

    fn list(&self) -> Value {
        dict([
            ("relative", "editor".into()),
            ("row", (self.row + 3).into()),
            ("col", self.col.into()),
            ("width", self.width.into()),
            ("height", self.list_height.into()),
            ("style", "minimal".into()),
            ("border", "rounded".into()),
            ("focusable", false.into()),
        ])
    }
}

/// 開き方。`<CR>`は今のwindow、`<C-s>`・`<C-v>`・`<C-t>`は分割・タブで開く。
#[derive(Clone, Copy)]
enum Open {
    Edit,
    Split,
    Vsplit,
    Tab,
}

impl Open {
    fn command(self) -> &'static str {
        match self {
            Open::Edit => "edit",
            Open::Split => "split",
            Open::Vsplit => "vsplit",
            Open::Tab => "tabedit",
        }
    }
}

fn set_prompt_keymaps(buf: Buffer) -> Result<()> {
    let map = |modes: &[&str], lhs: &str, f: fn()| -> Result<()> {
        let keymap = Keymap::new().noremap().silent().nowait().callback(f);
        for mode in modes {
            buf.set_keymap(mode, lhs, "", &keymap)?;
        }
        Ok(())
    };
    let both: &[&str] = &["i", "n"];
    map(both, "<CR>", || report(accept(Open::Edit)))?;
    map(both, "<C-s>", || report(accept(Open::Split)))?;
    map(both, "<C-v>", || report(accept(Open::Vsplit)))?;
    map(both, "<C-t>", || report(accept(Open::Tab)))?;
    for lhs in ["<C-n>", "<Down>"] {
        map(both, lhs, || report(select(1)))?;
    }
    for lhs in ["<C-p>", "<Up>"] {
        map(both, lhs, || report(select(-1)))?;
    }
    map(both, "<Esc>", close)?;
    map(both, "<C-c>", close)?;
    map(&["n"], "q", close)?;
    Ok(())
}

/// 入力欄の内容で絞り込み直す。結果は別スレッドから戻ったときに描画する。
fn refresh() {
    let Some((id, prompt_buf, items, generation, limit)) = with_session(|s| {
        (
            s.id,
            s.prompt_buf,
            s.items.clone(),
            s.generation.clone(),
            s.limit,
        )
    }) else {
        return;
    };
    let Some(items) = items else {
        return;
    };
    let query = prompt_buf
        .line_range(0, 1)
        .ok()
        .and_then(|lines| lines.into_iter().next())
        .unwrap_or_default();

    let current = generation.fetch_add(1, Ordering::AcqRel) + 1;
    let slot = Arc::new(Mutex::new(None));
    let result = slot.clone();
    let worker_items = items.clone();
    spawn(
        move || {
            let cancelled = || generation.load(Ordering::Acquire) != current;
            *lock(&result) = matcher::rank(&worker_items, &query, limit, cancelled);
        },
        move || {
            let Some(ranked) = lock(&slot).take() else {
                return;
            };
            let fresh =
                with_session(|s| s.id == id && s.generation.load(Ordering::Acquire) == current);
            if fresh == Some(true) {
                report(render(&items, ranked));
            }
        },
    );
}

fn render(items: &[String], ranked: Ranked) -> Result<()> {
    let shown: Vec<String> = ranked
        .hits
        .iter()
        .map(|hit| items[hit.index].clone())
        .collect();
    let Some((prompt_buf, list_buf, list_win)) = with_session(|s| {
        s.shown = shown.clone();
        s.selected = 0;
        (s.prompt_buf, s.list_buf, s.list_win)
    }) else {
        return Ok(());
    };

    let ns = create_namespace(NAMESPACE)?;
    list_buf.clear_namespace(ns)?;
    list_buf.set_lines(if shown.is_empty() {
        vec![String::new()]
    } else {
        shown
    })?;
    for (line, hit) in ranked.hits.iter().enumerate() {
        for &(start, end) in &hit.ranges {
            list_buf.set_extmark(
                ns,
                line,
                start,
                dict([("end_col", end.into()), ("hl_group", MATCH_HL.into())]),
            )?;
        }
    }
    if list_win.is_valid() {
        list_win.set_cursor(1, 0)?;
    }
    set_status(prompt_buf, &format!("{}/{}", ranked.matched, items.len()))
}

/// 入力欄の右端に件数などを出す。
fn set_status(prompt_buf: Buffer, text: &str) -> Result<()> {
    let ns = create_namespace(NAMESPACE)?;
    prompt_buf.set_extmark(
        ns,
        0,
        0,
        dict([
            ("id", STATUS_MARK.into()),
            (
                "virt_text",
                Value::List(vec![Value::List(vec![text.into(), "Comment".into()])]),
            ),
            ("virt_text_pos", "right_align".into()),
        ]),
    )
}

/// 選択を`delta`行動かす。端では止まる。
fn select(delta: i64) -> Result<()> {
    let Some((list_win, selected)) = with_session(|s| {
        let last = s.shown.len().saturating_sub(1);
        let next = s.selected.saturating_add_signed(delta as isize).min(last);
        s.selected = next;
        (s.list_win, next)
    }) else {
        return Ok(());
    };
    if list_win.is_valid() {
        list_win.set_cursor(selected + 1, 0)?;
    }
    Ok(())
}

/// 選択中のファイルを開く。候補がなければ閉じるだけ。
fn accept(how: Open) -> Result<()> {
    let path = with_session(|s| s.shown.get(s.selected).cloned()).flatten();
    close();
    let Some(path) = path else {
        return Ok(());
    };
    let escaped: String = call_function("fnameescape", [path.into()])?;
    exec(&format!("{} {escaped}", how.command()))
}

/// 閉じて、開く前のwindowへ戻る。開いていなければ何もしない。
fn close() {
    // 先に取り出すので、windowを閉じたときの`WinLeave`から呼ばれても何もしない。
    let Some(session) = SESSION.take() else {
        return;
    };
    // 動いている絞り込みを打ち切る。
    session.generation.fetch_add(1, Ordering::AcqRel);
    for win in [session.prompt_win, session.list_win] {
        if win.is_valid() {
            let _ = win.close();
        }
    }
    if session.origin.is_valid() {
        let _ = session.origin.set_current();
    }
    let _ = exec("stopinsert");
}
