//! ファイラー。ディレクトリを`filer:///path/`という名前のbufferで表示する。
//!
//! ファイルから`-`で親ディレクトリを開き、`nvim .`・`:e dir/`もこれで開く（netrwの置き換え）。
//! 各行は`/{id} {名前}`で、IDから元の項目を引く。bufferを編集して`:w`すると、
//! 作成・リネーム・移動・コピー・削除として反映する（`save`）。
//! 各行の左にgitの状態を出す（`git`）。`;ee`はfloatで開く。

mod git;
mod icon_table;
mod icons;
mod listing;
mod ops;
mod plan;
mod preview;
mod save;
mod view;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::nvim::{
    self, Buffer, Keymap, Result, Scope, Value, Window, api, call_function, create_autocmd,
    create_namespace, dict, echo, echo_err, exec, get_option, set_keymap, set_option, set_var,
};
use icons::Color;
use listing::Entry;
use view::Row;

const SCHEME: &str = "filer://";
const NAMESPACE: &str = "nvim_config_filer";
/// 編集で増えた行（`yyp`など）のIDを隠すextmarkの名前空間。
const EDIT_NAMESPACE: &str = "nvim_config_filer_edit";
const GIT_NAMESPACE: &str = "nvim_config_filer_git";
const FILETYPE: &str = "filer";
/// ファイラーを開く前のbuffer（`q`で戻る先）を持つwindow変数。
const RETURN_VAR: &str = "filer_return";
/// ファイラーのfloatであることを示すwindow変数。
const FLOAT_VAR: &str = "filer_float";
/// floatを開いたwindow（floatからファイルを開く先）を持つwindow変数。
const ORIGIN_VAR: &str = "filer_origin";
/// floatの周りの余白と最大幅（oil.nvimの設定に合わせる）。
const FLOAT_PADDING: i64 = 4;
const FLOAT_MAX_WIDTH: i64 = 100;

/// ファイラーのwindowで使うwindow option。他のbufferに移ったら、globalの値に戻す。
const WINDOW_OPTIONS: [(&str, WinValue); 8] = [
    // gitの状態（stage済みと作業ツリー）の2文字。
    ("signcolumn", WinValue::Str("yes:2")),
    ("conceallevel", WinValue::Int(3)),
    ("concealcursor", WinValue::Str("nvic")),
    ("wrap", WinValue::Bool(false)),
    ("list", WinValue::Bool(false)),
    ("spell", WinValue::Bool(false)),
    ("cursorcolumn", WinValue::Bool(false)),
    ("foldcolumn", WinValue::Str("0")),
];

#[derive(Clone, Copy)]
enum WinValue {
    Int(i64),
    Str(&'static str),
    Bool(bool),
}

impl From<WinValue> for Value {
    fn from(value: WinValue) -> Self {
        match value {
            WinValue::Int(n) => n.into(),
            WinValue::Str(s) => s.into(),
            WinValue::Bool(b) => b.into(),
        }
    }
}

/// IDで引ける項目。
struct Known {
    dir: PathBuf,
    entry: Entry,
}

thread_local! {
    /// パスごとのID。同じパスには同じIDを使い続ける。
    static IDS: RefCell<HashMap<PathBuf, u64>> = RefCell::new(HashMap::new());
    static ENTRIES: RefCell<HashMap<u64, Known>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(0) };
    static SHOW_HIDDEN: Cell<bool> = const { Cell::new(true) };
    /// 次に表示したときにカーソルを置く項目の名前（ディレクトリごと）。
    static PENDING: RefCell<HashMap<PathBuf, String>> = RefCell::new(HashMap::new());
    /// bufferごとの、最後に描いたときの行のID。
    static ORIGINAL: RefCell<HashMap<i32, Vec<u64>>> = RefCell::new(HashMap::new());
    /// bufferごとの、最後に始めたgitの読み取りの番号。古い結果は捨てる。
    static GIT_LATEST: RefCell<HashMap<i32, u64>> = RefCell::new(HashMap::new());
    static GIT_COUNTER: Cell<u64> = const { Cell::new(0) };
}

/// 最後に描いたときの`buf`の行のID。
fn original_ids(buf: Buffer) -> Vec<u64> {
    ORIGINAL.with_borrow(|o| o.get(&buf.handle()).cloned().unwrap_or_default())
}

/// IDの元の項目。
fn source(id: u64) -> Option<plan::Source> {
    ENTRIES.with_borrow(|entries| {
        entries.get(&id).map(|known| plan::Source {
            dir: known.dir.clone(),
            name: known.entry.name.clone(),
            is_dir: known.entry.is_dir(),
        })
    })
}

fn is_modified(buf: Buffer) -> bool {
    get_option::<bool>("modified", Scope::Buf(buf)).unwrap_or(false)
}

fn report(result: Result<()>) {
    if let Err(err) = result {
        echo_err(&format!("Filer: {err}"));
    }
}

/// ディレクトリのbuffer名。
pub fn url(dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    if dir.ends_with('/') {
        format!("{SCHEME}{dir}")
    } else {
        format!("{SCHEME}{dir}/")
    }
}

/// buffer名からディレクトリを読む。ファイラーのbufferでなければ`None`。
pub fn dir_of(name: &str) -> Option<PathBuf> {
    let rest = name.strip_prefix(SCHEME)?;
    let trimmed = rest.trim_end_matches('/');
    Some(PathBuf::from(if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }))
}

pub fn setup() -> Result<()> {
    // netrwを読み込ませない（ディレクトリはこのファイラーで開く）。
    set_var("loaded_netrw", 1)?;
    set_var("loaded_netrwPlugin", 1)?;

    create_autocmd(&["BufReadCmd"], &format!("{SCHEME}*"), false, |args| {
        if let Some(buf) = arg_buf(args) {
            report(render(buf));
        }
    })?;
    create_autocmd(&["BufWriteCmd"], &format!("{SCHEME}*"), false, |_| {
        report(save::save());
    })?;
    create_autocmd(&["BufEnter"], "*", true, |args| {
        if let Some(buf) = arg_buf(args) {
            report(hijack(buf));
        }
    })?;
    create_autocmd(&["BufWinEnter"], "*", false, |_| restore_window_options())?;

    create_autocmd(&["WinLeave"], "*", false, |_| close_float_later())?;

    let keymap = Keymap::new()
        .noremap()
        .silent()
        .desc("親ディレクトリを開く")
        .callback(|| report(open_parent()));
    set_keymap("n", "-", "", &keymap)?;
    let keymap = Keymap::new()
        .noremap()
        .silent()
        .desc("カレントディレクトリをfloatで開く")
        .callback(|| report(absolute(".").and_then(|dir| open_float(&dir))));
    set_keymap("n", ";ee", "", &keymap)?;
    nvim::create_user_command(
        "Filer",
        dict([("nargs", "?".into()), ("complete", "dir".into())]),
        |args| {
            let arg = args.get("args").and_then(Value::as_str).unwrap_or("");
            let arg = if arg.is_empty() { "." } else { arg };
            report(open_dir(&absolute(arg)?, None));
            Ok(())
        },
    )
}

fn arg_buf(args: &Value) -> Option<Buffer> {
    match args.get("buf") {
        Some(Value::Int(n)) => i32::try_from(*n).ok().map(Buffer::from),
        _ => None,
    }
}

/// 末尾の`/`を除いた絶対パス。
fn absolute(path: &str) -> Result<PathBuf> {
    let full: String = call_function("fnamemodify", [path.into(), ":p".into()])?;
    let trimmed = full.trim_end_matches('/');
    Ok(PathBuf::from(if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }))
}

fn escape(text: &str) -> Result<String> {
    call_function("fnameescape", [text.into()])
}

/// 今のwindowで`dir`を開く。`focus`があれば、その名前の項目にカーソルを置く。
fn open_dir(dir: &Path, focus: Option<String>) -> Result<()> {
    if let Some(name) = focus {
        PENDING.with_borrow_mut(|p| p.insert(dir.to_path_buf(), name));
    }
    exec(&format!("edit {}", escape(&url(dir))?))
}

/// ファイラーでは親ディレクトリを、ファイルではそのディレクトリを開き、元の項目にカーソルを置く。
fn open_parent() -> Result<()> {
    let buf = Buffer::current();
    let name = buf.name()?;
    if let Some(dir) = dir_of(&name) {
        let Some(parent) = dir.parent() else {
            return Ok(());
        };
        let focus = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        return open_dir(parent, focus);
    }
    let window = Window::current();
    let (dir, focus) = if name.is_empty() {
        (absolute(".")?, None)
    } else {
        let path = absolute(&name)?;
        let focus = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        (dir, focus)
    };
    // `q`で戻れるよう、開く前のbufferを覚える。
    window.set_var(RETURN_VAR, buf)?;
    open_dir(&dir, focus)
}

/// ディレクトリの名前のbuffer（`nvim .`、`:e dir/`）をファイラーに置き換える。
fn hijack(buf: Buffer) -> Result<()> {
    let name = buf.name()?;
    if name.is_empty() || name.starts_with(SCHEME) || buf != Buffer::current() {
        return Ok(());
    }
    if call_function::<i64>("isdirectory", [name.as_str().into()])? != 1 {
        return Ok(());
    }
    open_dir(&absolute(&name)?, None)?;
    if buf.is_valid() && buf != Buffer::current() {
        api::<()>(
            "nvim_buf_delete",
            [buf.into(), dict([("force", true.into())])],
        )?;
    }
    Ok(())
}

/// `dir`の`entry`にIDを割り当てる。
fn register(dir: &Path, entry: &Entry) -> u64 {
    let path = dir.join(&entry.name);
    let id = IDS.with_borrow_mut(|ids| {
        *ids.entry(path).or_insert_with(|| {
            let id = NEXT_ID.get() + 1;
            NEXT_ID.set(id);
            id
        })
    });
    ENTRIES.with_borrow_mut(|entries| {
        entries.insert(
            id,
            Known {
                dir: dir.to_path_buf(),
                entry: entry.clone(),
            },
        )
    });
    id
}

/// 行の項目（ディレクトリと項目）。
fn lookup(line: &str) -> Option<(PathBuf, Entry)> {
    let (id, _) = view::parse_id(line)?;
    ENTRIES.with_borrow(|entries| {
        entries
            .get(&id)
            .map(|known| (known.dir.clone(), known.entry.clone()))
    })
}

fn current_line(win: Window) -> Result<String> {
    let (row, _) = win.cursor()?;
    let buf = win.buf()?;
    let row = i64::try_from(row).unwrap_or(1);
    Ok(buf
        .line_range(row - 1, row)?
        .into_iter()
        .next()
        .unwrap_or_default())
}

/// カーソル下の項目。
fn entry_under_cursor() -> Result<Option<(PathBuf, Entry)>> {
    Ok(lookup(&current_line(Window::current())?))
}

/// ディレクトリの中身を読み直してbufferへ描く。
fn render(buf: Buffer) -> Result<()> {
    let Some(dir) = dir_of(&buf.name()?) else {
        return Ok(());
    };
    let win = Window::current();
    let shown_here = win.buf()? == buf;
    // 読み直しても、カーソル下の項目に留まる。
    let keep = if shown_here {
        lookup(&current_line(win)?).map(|(_, entry)| entry.name)
    } else {
        None
    };

    let entries = listing::read(&dir, SHOW_HIDDEN.get()).unwrap_or_else(|err| {
        echo_err(&format!("Filer: {}を読めません: {err}", dir.display()));
        Vec::new()
    });
    let ids: Vec<u64> = entries.iter().map(|e| register(&dir, e)).collect();
    let rows = view::rows(&entries, &ids);

    for (name, value) in [
        // `:w`を`BufWriteCmd`で受ける。
        ("buftype", Value::from("acwrite")),
        ("bufhidden", "hide".into()),
        ("buflisted", false.into()),
        ("swapfile", false.into()),
        ("modifiable", true.into()),
        // 描き直しをundoの履歴に残さない（`u`で前の一覧へ戻らないように）。
        ("undolevels", (-1).into()),
    ] {
        set_option(name, value, Scope::Buf(buf))?;
    }
    let lines: Vec<String> = rows.iter().map(|r| r.line.clone()).collect();
    buf.set_lines(if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    })?;
    // -123456はglobalの値を使う指定。
    set_option("undolevels", -123_456, Scope::Buf(buf))?;
    set_option("modified", false, Scope::Buf(buf))?;
    ORIGINAL.with_borrow_mut(|o| o.insert(buf.handle(), ids.clone()));
    decorate(buf, &rows)?;
    refresh_git(buf, &dir);

    if !buf.var::<bool>("filer_ready").unwrap_or(false) {
        setup_buffer(buf)?;
        buf.set_var("filer_ready", true)?;
    }
    if get_option::<String>("filetype", Scope::Buf(buf))? != FILETYPE {
        set_option("filetype", FILETYPE, Scope::Buf(buf))?;
    }

    if shown_here {
        apply_window_options()?;
        if is_float(win) {
            api::<()>(
                "nvim_win_set_config",
                [win.into(), dict([("title", float_title(&dir).into())])],
            )?;
        }
        let target = PENDING.with_borrow_mut(|p| p.remove(&dir)).or(keep);
        let index = target
            .and_then(|name| entries.iter().position(|e| e.name == name))
            .unwrap_or(0);
        let col = rows.get(index).map_or(0, |r| r.prefix);
        win.set_cursor(index + 1, col)?;
    }
    Ok(())
}

/// 装飾のextmark。行を消したら一緒に消える（次の行へ寄らない）ようにする。
fn mark(pairs: Vec<(&str, Value)>) -> Value {
    let mut pairs: Vec<(String, Value)> =
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    pairs.push(("invalidate".to_string(), true.into()));
    Value::Dict(pairs)
}

fn decorate(buf: Buffer, rows: &[Row]) -> Result<()> {
    define_highlights(rows)?;
    let ns = create_namespace(NAMESPACE)?;
    buf.clear_namespace(ns)?;
    for (line, row) in rows.iter().enumerate() {
        buf.set_extmark(
            ns,
            line,
            0,
            mark(vec![("end_col", row.prefix.into()), ("conceal", "".into())]),
        )?;
        let mut chunks = vec![Value::List(vec![
            format!("{} ", row.icon.glyph).into(),
            icons::group(row.icon.color).into(),
        ])];
        chunks.extend(
            row.columns
                .iter()
                .map(|(text, hl)| Value::List(vec![text.as_str().into(), (*hl).into()])),
        );
        buf.set_extmark(
            ns,
            line,
            row.prefix,
            mark(vec![
                ("virt_text", Value::List(chunks)),
                ("virt_text_pos", "inline".into()),
                // 名前の先頭に文字を入れても、列は名前の前に留まる。
                ("right_gravity", false.into()),
            ]),
        )?;
        if let Some(hl) = row.name_hl {
            buf.set_extmark(
                ns,
                line,
                row.prefix,
                mark(vec![
                    ("end_col", row.line.len().into()),
                    ("hl_group", hl.into()),
                    // 名前を書き換えても、新しい名前に色が付く。
                    ("right_gravity", false.into()),
                    ("end_right_gravity", true.into()),
                ]),
            )?;
        }
        if let Some(eol) = &row.eol {
            buf.set_extmark(
                ns,
                line,
                0,
                mark(vec![
                    (
                        "virt_text",
                        Value::List(vec![Value::List(vec![
                            eol.as_str().into(),
                            view::LINK_TARGET_HL.into(),
                        ])]),
                    ),
                    ("virt_text_pos", "eol".into()),
                ]),
            )?;
        }
    }
    Ok(())
}

/// gitの状態の文字と色。
fn git_hl(c: char) -> &'static str {
    match c {
        'A' => "FilerGitAdded",
        'D' => "FilerGitDeleted",
        'U' => "FilerGitUnmerged",
        '?' => "FilerGitUntracked",
        '!' => "FilerGitIgnored",
        _ => "FilerGitModified",
    }
}

/// gitの状態を別のthreadで読み、終わったら各行のsignに出す。
fn refresh_git(buf: Buffer, dir: &Path) {
    let generation = GIT_COUNTER.get() + 1;
    GIT_COUNTER.set(generation);
    GIT_LATEST.with_borrow_mut(|latest| latest.insert(buf.handle(), generation));
    let slot = Arc::new(Mutex::new(None));
    let filled = slot.clone();
    let dir = dir.to_path_buf();
    nvim::spawn(
        move || {
            let repo = git::read(&dir);
            if let Ok(mut slot) = filled.lock() {
                *slot = repo;
            }
        },
        move || {
            let latest = GIT_LATEST.with_borrow(|latest| latest.get(&buf.handle()).copied());
            if latest != Some(generation) || !buf.is_valid() {
                return;
            }
            let repo = slot.lock().ok().and_then(|mut slot| slot.take());
            report(show_git(buf, repo.as_ref()));
        },
    );
}

fn show_git(buf: Buffer, repo: Option<&git::Repo>) -> Result<()> {
    let ns = create_namespace(GIT_NAMESPACE)?;
    buf.clear_namespace(ns)?;
    let (Some(repo), Some(dir)) = (repo, dir_of(&buf.name()?)) else {
        return Ok(());
    };
    for (row, line) in buf.lines()?.iter().enumerate() {
        let Some((entry_dir, entry)) = lookup(line) else {
            continue;
        };
        if entry_dir != dir {
            continue;
        }
        let Some(status) = repo.status(&entry.name, entry.is_dir()) else {
            continue;
        };
        // 左にstage済み、右に作業ツリーの状態を出す（signは優先度の高い順に左から並ぶ）。
        for (c, priority) in [(status.index, 11), (status.worktree, 10)] {
            buf.set_extmark(
                ns,
                row,
                0,
                mark(vec![
                    ("sign_text", c.to_string().into()),
                    ("sign_hl_group", git_hl(c).into()),
                    ("priority", priority.into()),
                ]),
            )?;
        }
    }
    Ok(())
}

/// colorschemeの`:hi clear`で消えるため、描くたびに定義する。既存の定義は上書きしない。
fn define_highlights(rows: &[Row]) -> Result<()> {
    let set = |name: &str, opts: Value| api::<()>("nvim_set_hl", [0.into(), name.into(), opts]);
    for (name, link) in [
        (view::PERMISSION_HL, "Comment"),
        (view::SIZE_HL, "Number"),
        (view::LINK_HL, "Constant"),
        (view::LINK_TARGET_HL, "Comment"),
        ("FilerGitAdded", "Added"),
        ("FilerGitModified", "Changed"),
        ("FilerGitDeleted", "Removed"),
        ("FilerGitUnmerged", "DiagnosticError"),
        ("FilerGitUntracked", "Special"),
        ("FilerGitIgnored", "Comment"),
    ] {
        set(
            name,
            dict([("default", true.into()), ("link", link.into())]),
        )?;
    }
    let colors: HashSet<&str> = rows
        .iter()
        .filter_map(|r| match r.icon.color {
            Color::Hex(hex) => Some(hex),
            Color::Group(_) => None,
        })
        .collect();
    for hex in colors {
        set(
            &icons::group(Color::Hex(hex)),
            dict([("default", true.into()), ("fg", hex.into())]),
        )?;
    }
    Ok(())
}

/// ファイラーのwindowのoptionを設定する。
fn apply_window_options() -> Result<()> {
    for (name, value) in WINDOW_OPTIONS {
        set_option(name, value, Scope::Local)?;
    }
    Ok(())
}

/// ファイラー以外のbufferを表示したwindowで、ファイラーの値のまま残ったoptionをglobalの値に
/// 戻す。windowを移ったbufferは、直前のwindowのoptionを引き継ぐため。ftpluginなどが別の値に
/// した（ファイラーの値と違う）optionは変えない。
fn restore_window_options() {
    let is_filer = Buffer::current()
        .name()
        .is_ok_and(|name| name.starts_with(SCHEME));
    if is_filer {
        return;
    }
    for (name, value) in WINDOW_OPTIONS {
        let Ok(local) = get_option::<Value>(name, Scope::Local) else {
            continue;
        };
        if local == Value::from(value)
            && let Ok(global) = get_option::<Value>(name, Scope::Global)
            && global != local
        {
            let _ = set_option(name, global, Scope::Local);
        }
    }
}

/// 開き方。キーはoil.nvimの設定に合わせる。
#[derive(Clone, Copy)]
enum Open {
    Edit,
    Vsplit,
    Split,
    Tab,
}

#[derive(Clone, Copy)]
enum Act {
    Open(Open),
    Preview,
    Close,
    Refresh,
    Parent,
    Cwd,
    Cd,
    Tcd,
    External,
    ToggleHidden,
    Help,
}

const KEYMAPS: [(&str, Act, &str); 15] = [
    ("<CR>", Act::Open(Open::Edit), "開く"),
    ("<C-s>", Act::Open(Open::Vsplit), "縦に分割して開く"),
    ("<C-h>", Act::Open(Open::Split), "横に分割して開く"),
    ("<C-t>", Act::Open(Open::Tab), "タブで開く"),
    ("<C-p>", Act::Preview, "プレビューを開閉する"),
    ("q", Act::Close, "閉じて元のbufferへ戻る"),
    ("<C-l>", Act::Refresh, "読み直す"),
    ("-", Act::Parent, "親ディレクトリを開く"),
    ("_", Act::Cwd, "カレントディレクトリを開く"),
    ("`", Act::Cd, ":cdでこのディレクトリへ移る"),
    ("~", Act::Tcd, ":tcdでこのディレクトリへ移る"),
    ("gx", Act::External, "外部のアプリで開く"),
    ("g.", Act::ToggleHidden, "隠しファイルの表示を切り替える"),
    ("g?", Act::Help, "キーの一覧"),
    ("<2-LeftMouse>", Act::Open(Open::Edit), "開く"),
];

fn setup_buffer(buf: Buffer) -> Result<()> {
    for (lhs, act, desc) in KEYMAPS {
        let keymap = Keymap::new()
            .noremap()
            .silent()
            .nowait()
            .desc(desc)
            .callback(move || report(run(act)));
        buf.set_keymap("n", lhs, "", &keymap)?;
    }
    // 開いたままのbufferへ戻ったときは、読み直して最新にする。編集中なら編集を残す。
    buf.on(&["BufEnter"], move || {
        if buf == Buffer::current() && !is_modified(buf) {
            report(render(buf));
        }
    })?;
    buf.on(&["TextChanged", "TextChangedI"], move || {
        report(conceal_ids(buf))
    })?;
    buf.on(&["CursorMoved", "CursorMovedI"], || {
        report(on_cursor_moved())
    })
}

/// extmarkは行の複製に付いてこないため、編集のたびにすべての行のIDを隠し直す。
fn conceal_ids(buf: Buffer) -> Result<()> {
    let ns = create_namespace(EDIT_NAMESPACE)?;
    buf.clear_namespace(ns)?;
    for (row, line) in buf.lines()?.iter().enumerate() {
        if let Some((_, start)) = view::parse_id(line) {
            buf.set_extmark(
                ns,
                row,
                0,
                dict([("end_col", start.into()), ("conceal", "".into())]),
            )?;
        }
    }
    Ok(())
}

/// カーソルを名前より左へ行かせず、プレビューを追従させる。
fn on_cursor_moved() -> Result<()> {
    let win = Window::current();
    let line = current_line(win)?;
    if let Some((_, start)) = view::parse_id(&line) {
        let (row, col) = win.cursor()?;
        if col < start {
            win.set_cursor(row, start)?;
        }
    }
    if preview::is_open()
        && let Some((dir, entry)) = lookup(&line)
    {
        preview::update(&dir.join(&entry.name), entry.is_dir(), SHOW_HIDDEN.get())?;
    }
    Ok(())
}

fn run(act: Act) -> Result<()> {
    let buf = Buffer::current();
    let dir = dir_of(&buf.name()?).unwrap_or_else(|| PathBuf::from("."));
    match act {
        Act::Open(how) => select(how),
        Act::Preview => match entry_under_cursor()? {
            Some((dir, entry)) => {
                preview::toggle(&dir.join(&entry.name), entry.is_dir(), SHOW_HIDDEN.get())
            }
            None => Ok(()),
        },
        Act::Close => close(),
        Act::Refresh | Act::ToggleHidden if is_modified(buf) => {
            echo_err("Filer: 保存していない変更があります（:wで反映、:e!で破棄）");
            Ok(())
        }
        Act::Refresh => render(buf),
        Act::Parent => open_parent(),
        Act::Cwd => open_dir(&absolute(".")?, None),
        Act::Cd | Act::Tcd => {
            let cmd = if matches!(act, Act::Cd) { "cd" } else { "tcd" };
            exec(&format!("{cmd} {}", escape(&dir.to_string_lossy())?))?;
            echo(&format!("{cmd}: {}", dir.display()));
            Ok(())
        }
        Act::External => match entry_under_cursor()? {
            Some((dir, entry)) => {
                let path = dir.join(&entry.name).to_string_lossy().into_owned();
                call_function::<Value>("luaeval", ["vim.ui.open(_A)".into(), path.into()])
                    .map(|_| ())
            }
            None => Ok(()),
        },
        Act::ToggleHidden => {
            SHOW_HIDDEN.set(!SHOW_HIDDEN.get());
            render(buf)
        }
        Act::Help => {
            let lines: Vec<String> = KEYMAPS
                .iter()
                .filter(|(lhs, _, _)| !lhs.contains("Mouse"))
                .map(|(lhs, _, desc)| format!("{lhs:<8} {desc}"))
                .collect();
            echo(&lines.join("\n"));
            Ok(())
        }
    }
}

/// カーソル下の項目を開く。ディレクトリはファイラーで、ファイルは相対パスで開く。
/// 新しい行や名前を変えた行は、保存するまで開かない。
fn select(how: Open) -> Result<()> {
    let line = current_line(Window::current())?;
    let Some((dir, entry)) = lookup(&line) else {
        if !line.trim().is_empty() {
            echo_err("Filer: 新しい項目は、保存（:w）してから開いてください");
        }
        return Ok(());
    };
    let start = view::parse_id(&line).map_or(0, |(_, start)| start);
    if line[start..].trim_end_matches('/') != entry.name {
        echo_err("Filer: 名前を変えた項目は、保存（:w）してから開いてください");
        return Ok(());
    }
    let path = dir.join(&entry.name);
    let cmd = match how {
        Open::Edit => "edit",
        Open::Vsplit => "vsplit",
        Open::Split => "split",
        Open::Tab => "tabedit",
    };
    if entry.is_dir() && matches!(how, Open::Edit) {
        return exec(&format!("{cmd} {}", escape(&url(&path))?));
    }
    preview::close();
    // floatからは、floatを閉じてから元のwindowで開く。
    let win = Window::current();
    if is_float(win) {
        let origin = win.var::<Window>(ORIGIN_VAR).ok();
        win.close()?;
        if let Some(origin) = origin.filter(|w| w.is_valid()) {
            origin.set_current()?;
        }
    }
    if entry.is_dir() {
        return exec(&format!("{cmd} {}", escape(&url(&path))?));
    }
    let relative: String = call_function(
        "fnamemodify",
        [path.to_string_lossy().into_owned().into(), ":.".into()],
    )?;
    exec(&format!("{cmd} {}", escape(&relative)?))
}

/// 開く前のbufferへ戻る。無ければ空のbufferにする。
fn close() -> Result<()> {
    preview::close();
    let win = Window::current();
    if is_float(win) {
        return win.close();
    }
    let back = win
        .var::<i32>(RETURN_VAR)
        .ok()
        .map(Buffer::from)
        .filter(|b| b.is_valid() && b.name().is_ok_and(|n| !n.starts_with(SCHEME)));
    match back {
        Some(buf) => buf.set_current(),
        None => exec("enew"),
    }
}

fn is_float(win: Window) -> bool {
    win.var::<bool>(FLOAT_VAR).unwrap_or(false)
}

fn float_title(dir: &Path) -> String {
    let shown: String = call_function(
        "fnamemodify",
        [dir.to_string_lossy().into_owned().into(), ":~".into()],
    )
    .unwrap_or_else(|_| dir.to_string_lossy().into_owned());
    format!(" {shown} ")
}

/// `dir`をfloatで開く。今のファイルがその中にあれば、そこにカーソルを置く。
fn open_float(dir: &Path) -> Result<()> {
    let origin = Window::current();
    if is_float(origin) {
        return open_dir(dir, None);
    }
    let name = Buffer::current().name()?;
    let focus = (!name.is_empty() && !name.starts_with(SCHEME))
        .then(|| absolute(&name).ok())
        .flatten()
        .filter(|path| path.parent() == Some(dir))
        .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()));

    let columns: i64 = get_option("columns", Scope::Default)?;
    let lines: i64 = get_option("lines", Scope::Default)?;
    let cmdheight: i64 = get_option("cmdheight", Scope::Default)?;
    // 枠の2行・2列を除いた大きさ。
    let width = (columns - 2 * FLOAT_PADDING - 2).clamp(1, FLOAT_MAX_WIDTH);
    let height = (lines - cmdheight - 2 * FLOAT_PADDING - 2).max(1);
    let scratch = Buffer::create(false, true)?;
    set_option("bufhidden", "wipe", Scope::Buf(scratch))?;
    let win = Window::open(
        scratch,
        true,
        dict([
            ("relative", "editor".into()),
            ("row", ((lines - cmdheight - height) / 2 - 1).max(0).into()),
            ("col", ((columns - width) / 2 - 1).max(0).into()),
            ("width", width.into()),
            ("height", height.into()),
            ("border", "rounded".into()),
            ("title", float_title(dir).into()),
            ("title_pos", "center".into()),
        ]),
    )?;
    win.set_var(FLOAT_VAR, true)?;
    win.set_var(ORIGIN_VAR, origin)?;
    open_dir(dir, focus)
}

/// floatから他のwindowへ移ったら、floatを閉じる。WinLeaveの中では閉じられないため後で閉じる。
fn close_float_later() {
    let win = Window::current();
    if !is_float(win) {
        return;
    }
    let close = nvim::Function::unit(move || {
        if win.is_valid() && Window::current() != win {
            preview::close();
            let _ = win.close();
        }
    });
    if let Err(err) = call_function::<Value>("timer_start", [0.into(), close.into()]) {
        echo_err(&format!("Filer: floatを閉じられません: {err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_dir_of_round_trip() {
        assert_eq!(url(Path::new("/home/u")), "filer:///home/u/");
        assert_eq!(url(Path::new("/")), "filer:///");
        assert_eq!(dir_of("filer:///home/u/"), Some(PathBuf::from("/home/u")));
        assert_eq!(dir_of("filer:///"), Some(PathBuf::from("/")));
        assert_eq!(dir_of("/home/u"), None);
        for dir in ["/", "/a", "/a b/c"] {
            assert_eq!(dir_of(&url(Path::new(dir))), Some(PathBuf::from(dir)));
        }
    }
}
