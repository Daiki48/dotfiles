//! `:Finder {picker}`: ファイル・grep・buffer・履歴・git・LSPなどをあいまい検索して選ぶ
//! ファインダー。`vim.ui.select`もこれで選ぶ。
//!
//! 入力欄と一覧の2つのfloatを開く。候補の収集と絞り込みは別スレッドで行い、
//! 入力が変わるたびに前の絞り込みを打ち切る。描画するのは一覧に収まる件数だけ。
//!
//! 開いた直後は挿入モードで入力する。`<Esc>`でノーマルモードへ移ると一覧の操作になり、
//! `j`・`k`で選び、`i`・`a`で入力へ戻る。ノーマルモードの`<Esc>`・`q`で閉じる。
//! 今どちらを操作しているかは枠の色で示す。

mod files;
mod git;
mod github;
mod grep;
mod item;
mod lsp;
mod matcher;
mod sources;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::nvim::{
    self, Buffer, Error, Function, Keymap, Result, Scope, Value, Window, api, call_function,
    create_namespace, dict, echo, echo_err, exec, get_option, set_keymap, set_option, spawn,
};
use item::{Action, Item};
use sources::{Gather, Kind, LiveSearch, Picker, Remote};

/// 起動するキーと、開くpicker。
const KEYMAPS: [(&str, Kind); 28] = [
    (";sf", Kind::Files),
    (";sm", Kind::Smart),
    (";sh", Kind::Recent),
    (";bf", Kind::Buffers),
    (";sd", Kind::Dotfiles),
    (";pl", Kind::Projects),
    (";gr", Kind::Grep),
    (";gw", Kind::GrepWord),
    ("<leader>sH", Kind::CommandHistory),
    (";ss", Kind::SearchHistory),
    (";sq", Kind::Quickfix),
    (";sc", Kind::Colorschemes),
    (";gf", Kind::GitFiles),
    (";gs", Kind::GitStatus),
    (";gd", Kind::GitDiff),
    (";gl", Kind::GitLog),
    (";gc", Kind::GitLogFile),
    (";gb", Kind::GitBranches),
    (";ld", Kind::LspDefinitions),
    (";lD", Kind::LspDeclarations),
    (";lr", Kind::LspReferences),
    (";li", Kind::LspImplementations),
    (";lt", Kind::LspTypeDefinitions),
    (";ls", Kind::LspSymbols),
    (";lw", Kind::LspWorkspaceSymbols),
    (";hi", Kind::GithubIssues),
    (";hp", Kind::GithubPrs),
    (";hd", Kind::GithubDiscussions),
];

const NAMESPACE: &str = "nvim_config_finder";
/// 複数選択の印を描くnamespace。
const PICK_NAMESPACE: &str = "nvim_config_finder_pick";
const MATCH_HL: &str = "FinderMatch";
/// 操作している側（挿入モードは入力欄、ノーマルモードは一覧）の枠の色。
const FOCUS_HL: &str = "FinderFocus";
const FILETYPE: &str = "nvim_config_finder";
/// 入力欄の右端に件数を出すextmarkのid。
const STATUS_MARK: i64 = 1;

struct Session {
    id: u64,
    /// ファインダーを開く前のwindow。候補はここで開く。
    origin: Window,
    prompt_buf: Buffer,
    prompt_win: Window,
    list_buf: Buffer,
    list_win: Window,
    /// 一覧に描画できる行数。
    limit: usize,
    /// 集め終わるまでは`None`。`live`のときは使わない。
    items: Option<Arc<Vec<Item>>>,
    /// 入力のたびに集め直すpickerの検索。
    live: Option<LiveSearch>,
    /// 入力のたびにNeovimの中で問い合わせるpickerの検索。
    remote: Option<Remote>,
    /// `vim.ui.select`の呼び出しの番号。選ばずに閉じたら、そのことを返す。
    choice: Option<i64>,
    /// 絞り込みの世代。入力のたびに進め、古い世代の処理は途中でやめる。
    generation: Arc<AtomicU64>,
    /// 一覧に表示している候補の動作。
    shown: Vec<Action>,
    selected: usize,
    /// `pick`で開いたときの、選んだ値の受け取り先。
    pick: Option<Pick>,
}

/// `pick`の選び方と、選んだ値の受け取り先。
pub enum Pick {
    /// 1つ選ぶ。
    One(Box<dyn FnOnce(String)>),
    /// `<Tab>`で印を切り替え、`<CR>`で印の付いた値をまとめて返す。`selected`は最初の印。
    Many {
        selected: Vec<String>,
        done: Box<dyn FnOnce(Vec<String>)>,
    },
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
    lsp::setup()?;
    for (lhs, kind) in KEYMAPS {
        let keymap = Keymap::new()
            .noremap()
            .silent()
            .desc(&format!("Finder: {}", kind.name()))
            .callback(move || report(open(kind)));
        set_keymap("n", lhs, "", &keymap)?;
    }
    let names: Vec<&str> = Kind::ALL.iter().map(|kind| kind.name()).collect();
    let complete = Function::new(move |_| Ok::<_, nvim::Error>(names.clone()));
    nvim::create_user_command(
        "Finder",
        dict([("nargs", "?".into()), ("complete", complete.into())]),
        |args| {
            let name = args.get("args").and_then(Value::as_str).unwrap_or("");
            let kind = if name.is_empty() {
                Some(Kind::Files)
            } else {
                Kind::from_name(name)
            };
            match kind {
                Some(kind) => report(open(kind)),
                None => echo_err(&format!("Finder: 不明なpickerです: {name}")),
            }
            Ok(())
        },
    )
}

fn open(kind: Kind) -> Result<()> {
    close();
    // LSPの結果を待ってから開く（1件ならそこへ移るだけ）。
    if let Some((method, title, mode)) = kind.lsp_request() {
        return lsp::request(method, title, mode);
    }
    // カーソル下の単語や今のbufferは、windowを開く前に読む。
    show(sources::build(kind)?)
}

/// `collect`が別スレッドで集めた値から選ばせ、選んだら`pick`の受け取り先へ渡す。
/// 選ばずに閉じたら何も渡さない。複数選択では、最初の印の値が候補になくても候補に加える。
pub fn pick(
    title: &str,
    collect: Box<dyn FnOnce() -> std::result::Result<Vec<String>, String> + Send>,
    pick: Pick,
) -> Result<()> {
    let marked = match &pick {
        Pick::Many { selected, .. } => selected.clone(),
        Pick::One(_) => Vec::new(),
    };
    let many = matches!(pick, Pick::Many { .. });
    let gather = Gather::Background(Box::new(move || match collect() {
        Ok(mut values) => {
            for value in marked {
                if !values.contains(&value) {
                    values.push(value);
                }
            }
            values
                .into_iter()
                .map(|value| Item::new(value.clone(), Action::Pick(value)))
                .collect()
        }
        Err(err) => vec![Item::new(format!("取得できません: {err}"), Action::None)],
    }));
    show(Picker {
        title: title.to_string(),
        gather,
        choice: None,
    })?;
    let prompt_buf = with_session(|s| {
        s.pick = Some(pick);
        s.prompt_buf
    });
    if let (Some(buf), true) = (prompt_buf, many) {
        let keymap = Keymap::new()
            .noremap()
            .silent()
            .nowait()
            .callback(|| report(toggle()));
        for mode in ["i", "n"] {
            buf.set_keymap(mode, "<Tab>", "", &keymap)?;
        }
    }
    Ok(())
}

/// 複数選択で、選択中の候補の印を切り替え、次の候補へ移る。
fn toggle() -> Result<()> {
    with_session(|s| {
        let Some(Action::Pick(value)) = s.shown.get(s.selected).cloned() else {
            return;
        };
        if let Some(Pick::Many { selected, .. }) = &mut s.pick {
            match selected.iter().position(|v| *v == value) {
                Some(index) => {
                    selected.remove(index);
                }
                None => selected.push(value),
            }
        }
    });
    draw_marks()?;
    select(1)
}

/// 複数選択の印を一覧の行頭に描く。
fn draw_marks() -> Result<()> {
    let Some(Some((list_buf, marks))) = with_session(|s| match &s.pick {
        Some(Pick::Many { selected, .. }) => Some((
            s.list_buf,
            s.shown
                .iter()
                .map(|action| match action {
                    Action::Pick(value) => Some(selected.contains(value)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        _ => None,
    }) else {
        return Ok(());
    };
    let ns = create_namespace(PICK_NAMESPACE)?;
    list_buf.clear_namespace(ns)?;
    for (line, mark) in marks.into_iter().enumerate() {
        let Some(on) = mark else {
            continue;
        };
        let (text, hl) = if on {
            ("● ", MATCH_HL)
        } else {
            ("○ ", "Comment")
        };
        list_buf.set_extmark(
            ns,
            line,
            0,
            dict([
                (
                    "virt_text",
                    Value::List(vec![Value::List(vec![text.into(), hl.into()])]),
                ),
                ("virt_text_pos", "inline".into()),
            ]),
        )?;
    }
    Ok(())
}

/// `picker`を開く。
fn show(picker: Picker) -> Result<()> {
    close();
    // colorschemeの`:hi clear`で消えるため、開くたびに定義する。既存の定義は上書きしない。
    for name in [MATCH_HL, FOCUS_HL] {
        api::<()>(
            "nvim_set_hl",
            [
                0.into(),
                name.into(),
                dict([("default", true.into()), ("link", "Special".into())]),
            ],
        )?;
    }

    let origin = Window::current();
    let layout = Layout::new()?;

    let list_buf = scratch_buffer()?;
    let list_win = Window::open(list_buf, false, layout.list())?;
    set_option("cursorline", true, Scope::Win(list_win))?;

    let prompt_buf = scratch_buffer()?;
    // 補完（blink.cmp）を入力欄で動かさない。
    prompt_buf.set_var("completion", false)?;
    let prompt_win = Window::open(prompt_buf, true, layout.prompt(&picker.title))?;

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
        live: None,
        remote: None,
        choice: picker.choice,
        generation: Arc::new(AtomicU64::new(0)),
        shown: Vec::new(),
        selected: 0,
        pick: None,
    }));

    let ready = (|| {
        set_prompt_keymaps(prompt_buf)?;
        prompt_buf.on(&["TextChangedI", "TextChanged"], refresh)?;
        prompt_buf.on(&["InsertEnter"], || report(show_focus(false)))?;
        prompt_buf.on(&["InsertLeave"], || report(show_focus(true)))?;
        show_focus(false)?;
        // 一覧をクリックしたときなど、入力欄から離れたら閉じる。
        prompt_buf.on(&["WinLeave"], close)?;
        exec("startinsert")
    })();
    if let Err(err) = ready {
        close();
        return Err(err);
    }

    match picker.gather {
        Gather::Ready(items) => {
            with_session(|s| s.items = Some(Arc::new(items)));
            refresh();
        }
        Gather::Live(search) => {
            with_session(|s| s.live = Some(search));
            refresh();
        }
        Gather::Remote(remote) => {
            with_session(|s| s.remote = Some(remote));
            refresh();
        }
        Gather::Background(collect) => {
            set_status(prompt_buf, "読み込み中…")?;
            let slot = Arc::new(Mutex::new(Vec::new()));
            let found = slot.clone();
            spawn(
                move || *lock(&found) = collect(),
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
        }
    }
    Ok(())
}

/// 操作している側の枠に色を付ける。`list`なら一覧（ノーマルモード）、でなければ入力欄。
fn show_focus(list: bool) -> Result<()> {
    let Some((prompt_win, list_win)) = with_session(|s| (s.prompt_win, s.list_win)) else {
        return Ok(());
    };
    let focused = format!("FloatBorder:{FOCUS_HL}");
    let (prompt, listed) = if list {
        ("", focused.as_str())
    } else {
        (focused.as_str(), "")
    };
    if prompt_win.is_valid() {
        set_option("winhighlight", prompt, Scope::Win(prompt_win))?;
    }
    if list_win.is_valid() {
        let value = format!("Normal:NormalFloat,CursorLine:Visual,{listed}");
        set_option(
            "winhighlight",
            value.trim_end_matches(','),
            Scope::Win(list_win),
        )?;
    }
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

    fn prompt(&self, title: &str) -> Value {
        dict([
            ("relative", "editor".into()),
            ("row", self.row.into()),
            ("col", self.col.into()),
            ("width", self.width.into()),
            ("height", 1.into()),
            ("style", "minimal".into()),
            ("border", "rounded".into()),
            ("title", format!(" {title} ").into()),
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    Edit,
    Split,
    Vsplit,
    Tab,
}

/// 入力欄のキーで行う、ファインダーを閉じる操作。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finish {
    Accept(Open),
    Close,
}

impl Finish {
    const ALL: [(&str, Finish); 6] = [
        ("<CR>", Finish::Accept(Open::Edit)),
        ("<C-s>", Finish::Accept(Open::Split)),
        ("<C-v>", Finish::Accept(Open::Vsplit)),
        ("<C-t>", Finish::Accept(Open::Tab)),
        ("<Esc>", Finish::Close),
        ("<C-c>", Finish::Close),
    ];

    fn run(self) {
        match self {
            Finish::Accept(how) => report(accept(how)),
            Finish::Close => close(),
        }
    }
}

/// `require("nvim_config").finder_locations(token, items)`の入口。
pub fn receive_locations(token: i64, items: &[Value]) {
    lsp::receive(token, items);
}

/// `require("nvim_config").finder_deliver(session, generation, items)`の入口。
pub fn deliver_symbols(session: i64, generation: i64, items: &[Value]) {
    let (Ok(session), Ok(generation)) = (u64::try_from(session), u64::try_from(generation)) else {
        return;
    };
    deliver(
        session,
        generation,
        lsp::items(items, lsp::Mode::WorkspaceSymbol),
    );
}

/// `require("nvim_config").finder_select(id, prompt, texts)`の入口。
pub fn ui_select(id: i64, prompt: &str, texts: &[Value]) {
    if let Err(err) = lsp::select(id, prompt, texts) {
        // 開けなければ、選ばなかったことを返す。
        lsp::resolve(id, None);
        echo_err(&format!("Finder: {err}"));
    }
}

/// `require("nvim_config").finder_finish(n)`の入口。`n`は`Finish::ALL`の位置。
pub fn finish(index: i64) {
    if let Some((_, finish)) = usize::try_from(index).ok().and_then(|i| Finish::ALL.get(i)) {
        finish.run();
    }
}

impl Open {
    /// ファイルを開くコマンド。
    fn edit(self) -> &'static str {
        match self {
            Open::Edit => "edit",
            Open::Split => "split",
            Open::Vsplit => "vsplit",
            Open::Tab => "tabedit",
        }
    }

    /// bufferやquickfixへ移る前に、移る先のwindowを用意する。
    fn prepare(self) -> Result<()> {
        match self {
            Open::Edit => Ok(()),
            Open::Split => exec("split"),
            Open::Vsplit => exec("vsplit"),
            Open::Tab => exec("tab split"),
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
    // 挿入モードのまま別のwindowへ移ると、挿入モードを抜けたときにそこでカーソルが
    // 1文字戻る。先に入力欄で挿入モードを抜けてから実行する。
    // 挿入モードの`<Esc>`は割り当てず、ノーマルモードへ移って一覧を操作する。
    let plain = Keymap::new().noremap().silent().nowait();
    for (index, (lhs, finish)) in Finish::ALL.into_iter().enumerate() {
        if lhs != "<Esc>" {
            let rhs = format!("<Esc><Cmd>lua require('nvim_config').finder_finish({index})<CR>");
            buf.set_keymap("i", lhs, &rhs, &plain)?;
        }
        let keymap = plain.clone().callback(move || finish.run());
        buf.set_keymap("n", lhs, "", &keymap)?;
    }
    let both: &[&str] = &["i", "n"];
    for lhs in ["<C-n>", "<Down>"] {
        map(both, lhs, || report(select(1)))?;
    }
    for lhs in ["<C-p>", "<Up>"] {
        map(both, lhs, || report(select(-1)))?;
    }
    // ノーマルモードは一覧の操作。入力へ戻るのは`i`・`a`など通常のキー。
    map(&["n"], "j", || report(select(1)))?;
    map(&["n"], "k", || report(select(-1)))?;
    map(&["n"], "gg", || report(select(i64::MIN)))?;
    map(&["n"], "G", || report(select(i64::MAX)))?;
    map(&["n"], "q", close)?;
    Ok(())
}

/// 一覧の1行。
struct Row {
    text: String,
    ranges: Vec<(usize, usize)>,
    action: Action,
}

/// 入力欄の内容で絞り込み直す。結果は別スレッドから戻ったときに描画する。
fn refresh() {
    let Some((id, prompt_buf, items, live, remote, generation, limit)) = with_session(|s| {
        (
            s.id,
            s.prompt_buf,
            s.items.clone(),
            s.live.clone(),
            s.remote.clone(),
            s.generation.clone(),
            s.limit,
        )
    }) else {
        return;
    };
    let query = prompt_buf
        .line_range(0, 1)
        .ok()
        .and_then(|lines| lines.into_iter().next())
        .unwrap_or_default();

    let current = generation.fetch_add(1, Ordering::AcqRel) + 1;
    if let Some(remote) = remote {
        // 結果は`deliver`に届く。古い世代の結果は捨てる。
        remote(id, current, &query);
        return;
    }
    let slot = Arc::new(Mutex::new(None));
    let result = slot.clone();
    let work: Box<dyn FnOnce() -> Option<(Vec<Row>, String)> + Send> = if let Some(search) = live {
        Box::new(move || {
            let cancelled = || generation.load(Ordering::Acquire) != current;
            search(&query, &cancelled).map(|found| live_rows(found, limit))
        })
    } else if let Some(items) = items {
        Box::new(move || {
            let cancelled = || generation.load(Ordering::Acquire) != current;
            let ranked = matcher::rank(&items, &query, limit, cancelled)?;
            let rows = ranked
                .hits
                .into_iter()
                .map(|hit| {
                    let item = &items[hit.index];
                    // 入力が空なら、集めたときの強調（grepの一致）を使う。
                    let ranges = if query.trim().is_empty() {
                        item.marks.clone()
                    } else {
                        hit.ranges
                    };
                    Row {
                        text: item.text.clone(),
                        ranges,
                        action: item.action.clone(),
                    }
                })
                .collect();
            Some((rows, format!("{}/{}", ranked.matched, items.len())))
        })
    } else {
        // まだ集め終わっていない。集め終わったときに呼び直される。
        return;
    };
    spawn(
        move || *lock(&result) = work(),
        move || {
            let Some((rows, status)) = lock(&slot).take() else {
                return;
            };
            let fresh =
                with_session(|s| s.id == id && s.generation.load(Ordering::Acquire) == current);
            if fresh == Some(true) {
                report(render(rows, &status));
            }
        },
    );
}

/// `Gather::Remote`の問い合わせの結果を、届いた順のまま描画する。
pub fn deliver(session: u64, generation: u64, items: Vec<Item>) {
    let limit = with_session(|s| {
        (s.id == session && s.generation.load(Ordering::Acquire) == generation).then_some(s.limit)
    })
    .flatten();
    let Some(limit) = limit else {
        return;
    };
    let total = items.len();
    let rows = items
        .into_iter()
        .take(limit)
        .map(|item| Row {
            text: item.text,
            ranges: item.marks,
            action: item.action,
        })
        .collect();
    report(render(rows, &total.to_string()));
}

/// grepの結果を、検索の順のまま一覧に収まる件数だけ行にする。
fn live_rows(found: grep::Found, limit: usize) -> (Vec<Row>, String) {
    let status = match &found.error {
        Some(error) => error
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect(),
        None if found.truncated => format!("{}+", found.items.len()),
        None => found.items.len().to_string(),
    };
    let rows = found
        .items
        .into_iter()
        .take(limit)
        .map(|item| Row {
            text: item.text,
            ranges: item.marks,
            action: item.action,
        })
        .collect();
    (rows, status)
}

fn render(rows: Vec<Row>, status: &str) -> Result<()> {
    let actions: Vec<Action> = rows.iter().map(|row| row.action.clone()).collect();
    let Some((prompt_buf, list_buf, list_win)) = with_session(|s| {
        s.shown = actions;
        s.selected = 0;
        (s.prompt_buf, s.list_buf, s.list_win)
    }) else {
        return Ok(());
    };

    let ns = create_namespace(NAMESPACE)?;
    list_buf.clear_namespace(ns)?;
    let mut lines: Vec<String> = rows.iter().map(|row| row.text.replace('\n', " ")).collect();
    if lines.is_empty() {
        lines.push(String::new());
    }
    list_buf.set_lines(lines)?;
    for (line, row) in rows.iter().enumerate() {
        for &(start, end) in &row.ranges {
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
    draw_marks()?;
    set_status(prompt_buf, status)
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

/// 選択中の候補を実行する。候補がなければ閉じるだけ。
fn accept(how: Open) -> Result<()> {
    let (action, pick) = with_session(|s| {
        let action = s.shown.get(s.selected).cloned();
        if matches!(action, Some(Action::Choice { .. })) {
            // 選んだことを返すので、閉じたときに「選ばなかった」とは返さない。
            s.choice = None;
        }
        (action, s.pick.take())
    })
    .unwrap_or_default();
    close();
    match (pick, action) {
        (Some(Pick::Many { selected, done }), _) => {
            done(selected);
            Ok(())
        }
        (Some(Pick::One(done)), Some(Action::Pick(value))) => {
            done(value);
            Ok(())
        }
        (Some(Pick::One(_)), _) => Ok(()),
        (None, Some(action)) => perform(action, how),
        (None, None) => Ok(()),
    }
}

/// 候補の動作を実行する。ファイル・buffer・quickfix以外では`how`を使わない。
fn perform(action: Action, how: Open) -> Result<()> {
    match action {
        Action::File { path, pos } => {
            // `<C-o>`で戻れるよう、移る前の位置をjumplistに残す。
            exec("normal! m'")?;
            // 今のbufferのファイルなら開き直さない（`:edit`で読み直すとLSPなどが付け直しになる）。
            let same = how == Open::Edit
                && Buffer::current()
                    .name()
                    .is_ok_and(|name| !name.is_empty() && Path::new(&name) == path);
            if !same {
                // カレントディレクトリの中なら、buffer名を相対パスにする。
                let path: String = call_function(
                    "fnamemodify",
                    [path.to_string_lossy().into_owned().into(), ":.".into()],
                )?;
                let escaped: String = call_function("fnameescape", [path.into()])?;
                exec(&format!("{} {escaped}", how.edit()))?;
            }
            if let Some((line, col)) = pos {
                // 行が消えているなどで移れなくても、ファイルは開いたままにする。
                if Window::current().set_cursor(line, col).is_ok() {
                    exec("normal! zv")?;
                }
            }
            Ok(())
        }
        Action::Buffer(buf) => {
            how.prepare()?;
            exec(&format!("buffer {buf}"))
        }
        Action::Quickfix(index) => {
            how.prepare()?;
            exec(&format!("cc {index}"))
        }
        // 入力したのと同じように実行し、履歴にも残す。
        Action::Command(cmd) => feed(&format!(":{cmd}\r")),
        Action::Search(pattern) => feed(&format!("/{pattern}\r")),
        Action::Colorscheme(name) => exec(&format!("colorscheme {name}")),
        Action::Project(root) => {
            let root = root.to_string_lossy().into_owned();
            let escaped: String = call_function("fnameescape", [root.into()])?;
            exec(&format!("tcd {escaped}"))?;
            open(Kind::Files)
        }
        Action::Commit { root, hash, file } => show_commit(&root, &hash, file.as_deref(), how),
        Action::Branch { root, name } => {
            switch_branch(&root, &name);
            Ok(())
        }
        Action::Choice { id, index } => {
            lsp::resolve(id, Some(index));
            Ok(())
        }
        Action::GitHub(item) => crate::harness::open_github(item),
        Action::Pick(_) | Action::None => Ok(()),
    }
}

/// LSPの結果が1件だけのとき、選ばずにそこへ移る。
fn jump(action: Option<Action>) -> Result<()> {
    match action {
        Some(action) => perform(action, Open::Edit),
        None => Ok(()),
    }
}

/// commitの内容を`gitshow://{hash}`というbufferに出す。`file`があれば、その差分へ移る。
fn show_commit(root: &Path, hash: &str, file: Option<&Path>, how: Open) -> Result<()> {
    let output =
        git::run(root, &["show", "--no-color", "--no-ext-diff", hash]).map_err(Error::new)?;
    let lines: Vec<String> = String::from_utf8_lossy(&output)
        .lines()
        .map(str::to_string)
        .collect();
    how.prepare()?;
    let name = format!("gitshow://{hash}");
    let existing = Buffer::list()
        .into_iter()
        .find(|buf| buf.name().is_ok_and(|n| n == name));
    let buf = match existing {
        Some(buf) => buf,
        None => {
            let buf = Buffer::create(false, true)?;
            set_option("bufhidden", "wipe", Scope::Buf(buf))?;
            buf.set_lines(lines.clone())?;
            set_option("modifiable", false, Scope::Buf(buf))?;
            set_option("filetype", "git", Scope::Buf(buf))?;
            buf.set_name(&name)?;
            buf
        }
    };
    exec("normal! m'")?;
    api::<()>("nvim_win_set_buf", [0.into(), buf.into()])?;
    // ファイルの履歴から選んだときは、そのファイルの差分を先頭に出す。
    let relative = file.and_then(|f| f.strip_prefix(root).ok());
    if let Some(relative) = relative {
        let header = format!("diff --git a/{}", relative.to_string_lossy());
        if let Some(index) = lines.iter().position(|line| line.starts_with(&header)) {
            Window::current().set_cursor(index + 1, 0)?;
            exec("normal! zt")?;
        }
    }
    Ok(())
}

/// branchへ切り替える。リモートbranchは、それを追うローカルbranchへ切り替える。
fn switch_branch(root: &Path, name: &str) {
    let remotes: Vec<String> = git::run(root, &["remote"])
        .map(|output| {
            String::from_utf8_lossy(&output)
                .lines()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let local = git::local_name(name, &remotes);
    match git::run(root, &["switch", &local]) {
        Ok(_) => {
            // 切り替えで変わったファイルを読み直す。
            let _ = exec("checktime");
            echo(&format!("Finder: {local}へ切り替えました"));
        }
        Err(message) => echo_err(&format!("Finder: {local}へ切り替えられません: {message}")),
    }
}

/// キーを入力したものとして送る（mappingは使わない）。
fn feed(keys: &str) -> Result<()> {
    call_function("feedkeys", [keys.into(), "nt".into()])
}

/// 閉じて、開く前のwindowへ戻る。開いていなければ何もしない。
fn close() {
    // 先に取り出すので、windowを閉じたときの`WinLeave`から呼ばれても何もしない。
    let Some(session) = SESSION.take() else {
        return;
    };
    // 動いている絞り込みを打ち切る。
    session.generation.fetch_add(1, Ordering::AcqRel);
    // `vim.ui.select`で選ばずに閉じた。
    if let Some(id) = session.choice {
        lsp::resolve(id, None);
    }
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
