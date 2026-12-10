//! ファイラーのプレビュー。右に分割したwindowへ、カーソル下の項目の中身を出す。
//! floatのファイラーでは、floatを左半分に縮め、右半分に別のfloatを開く。
//! ファイルは読み込まずに先頭だけを表示用のbufferへ写すので、LSPなどは動かない。

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::nvim::{Buffer, Result, Scope, Value, Window, api, call_function, dict, set_option};

use super::listing;

/// 読む大きさと行数の上限。
const MAX_BYTES: u64 = 64 * 1024;
const MAX_LINES: usize = 500;
const WINDOW_VAR: &str = "filer_preview";
/// プレビューのために縮めたfloatの、元の幅。
const FLOAT_WIDTH_VAR: &str = "filer_float_width";

/// 今のtabのプレビューwindow。
fn find() -> Option<Window> {
    Window::list_in_tab()
        .ok()?
        .into_iter()
        .find(|win| win.var::<bool>(WINDOW_VAR).unwrap_or(false))
}

pub fn is_open() -> bool {
    find().is_some()
}

pub fn close() {
    if let Some(win) = find() {
        let _ = win.close();
    }
    // 縮めたfloatを元の幅に戻す。
    for win in Window::list_in_tab().unwrap_or_default() {
        if let Ok(width) = win.var::<i64>(FLOAT_WIDTH_VAR) {
            let _ = api::<()>(
                "nvim_win_set_config",
                [win.into(), dict([("width", width.into())])],
            );
            let _ = win.del_var(FLOAT_WIDTH_VAR);
        }
    }
}

fn number(config: &Value, key: &str) -> i64 {
    match config.get(key) {
        Some(Value::Int(n)) => *n,
        #[allow(clippy::cast_possible_truncation)]
        Some(Value::Float(f)) => *f as i64,
        _ => 0,
    }
}

/// floatを左半分に縮め、右半分に開くプレビューの設定を返す。
fn beside(win: Window, config: &Value) -> Result<Value> {
    let (row, col) = (number(config, "row"), number(config, "col"));
    let (width, height) = (number(config, "width"), number(config, "height"));
    // 枠の2列を除いて半分ずつにする。
    let left = ((width - 2) / 2).max(1);
    win.set_var(FLOAT_WIDTH_VAR, width)?;
    api::<()>(
        "nvim_win_set_config",
        [win.into(), dict([("width", left.into())])],
    )?;
    Ok(dict([
        ("relative", "editor".into()),
        ("row", row.into()),
        ("col", (col + left + 2).into()),
        ("width", (width - left - 2).max(1).into()),
        ("height", height.into()),
        ("border", "rounded".into()),
        ("focusable", false.into()),
    ]))
}

/// 開いていれば閉じ、なければ今のwindowの右に開いて`path`を出す。
pub fn toggle(path: &Path, is_dir: bool, show_hidden: bool) -> Result<()> {
    if find().is_some() {
        close();
        return Ok(());
    }
    let current = Window::current();
    let config: Value = api("nvim_win_get_config", [current.into()])?;
    // floatは分割できないため、隣に別のfloatを開く。
    let placement = if config
        .get("relative")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.is_empty())
    {
        beside(current, &config)?
    } else {
        dict([("split", "right".into()), ("win", current.into())])
    };
    let buf = scratch()?;
    let win = Window::open(buf, false, placement)?;
    win.set_var(WINDOW_VAR, true)?;
    show(win, path, is_dir, show_hidden)
}

/// プレビューが開いていれば、`path`に切り替える。
pub fn update(path: &Path, is_dir: bool, show_hidden: bool) -> Result<()> {
    match find() {
        Some(win) => show(win, path, is_dir, show_hidden),
        None => Ok(()),
    }
}

fn scratch() -> Result<Buffer> {
    let buf = Buffer::create(false, true)?;
    set_option("bufhidden", "wipe", Scope::Buf(buf))?;
    Ok(buf)
}

fn show(win: Window, path: &Path, is_dir: bool, show_hidden: bool) -> Result<()> {
    let shown = path.to_string_lossy().into_owned();
    if win.var::<String>("filer_preview_path").ok().as_deref() == Some(shown.as_str()) {
        return Ok(());
    }
    let (lines, text) = lines(path, is_dir, show_hidden);
    let buf = scratch()?;
    buf.set_lines(lines)?;
    set_option("modifiable", false, Scope::Buf(buf))?;
    api::<()>("nvim_win_set_buf", [win.into(), buf.into()])?;
    win.set_var("filer_preview_path", shown.as_str())?;
    if text {
        highlight(buf, &shown)?;
    }
    Ok(())
}

/// 拡張子などから言語を推し、treesitterで色を付ける。使えなければsyntaxを使う。
/// `filetype`は設定しない（ftpluginやLSPを動かさないため）。
fn highlight(buf: Buffer, path: &str) -> Result<()> {
    let filetype: Value = call_function(
        "luaeval",
        ["vim.filetype.match({ filename = _A })".into(), path.into()],
    )?;
    let Value::Str(filetype) = filetype else {
        return Ok(());
    };
    let started: Value = call_function(
        "luaeval",
        [
            "pcall(vim.treesitter.start, _A[1], vim.treesitter.language.get_lang(_A[2]))".into(),
            Value::List(vec![buf.into(), filetype.as_str().into()]),
        ],
    )?;
    if started != Value::Bool(true) {
        set_option("syntax", filetype, Scope::Buf(buf))?;
    }
    Ok(())
}

/// 表示する行と、文字列として色を付けてよいか。
pub fn lines(path: &Path, is_dir: bool, show_hidden: bool) -> (Vec<String>, bool) {
    if is_dir {
        let lines = match listing::read(path, show_hidden) {
            Ok(entries) => entries
                .into_iter()
                .map(|e| {
                    let suffix = if e.is_dir() { "/" } else { "" };
                    format!("{}{suffix}", e.name)
                })
                .collect(),
            Err(err) => vec![format!("読めません: {err}")],
        };
        return (lines, false);
    }
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|f| f.take(MAX_BYTES).read_to_end(&mut bytes));
    if let Err(err) = read {
        return (vec![format!("読めません: {err}")], false);
    }
    if bytes.contains(&0) {
        return (vec!["（バイナリファイル）".to_string()], false);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text
        .lines()
        .take(MAX_LINES)
        .map(|line| line.replace('\r', ""))
        .collect();
    (lines, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lines_for_text_binary_dir_and_missing() {
        let root = std::env::temp_dir().join(format!("nvim-config-preview-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/a.txt"), "").unwrap();
        fs::write(root.join("text.txt"), "one\r\ntwo\n").unwrap();
        fs::write(root.join("bin"), [1, 0, 2]).unwrap();
        let many: String = (0..1000).map(|i| format!("{i}\n")).collect();
        fs::write(root.join("many.txt"), many).unwrap();

        let text = lines(&root.join("text.txt"), false, true);
        let bin = lines(&root.join("bin"), false, true);
        let dir = lines(&root.join("dir"), true, true);
        let many = lines(&root.join("many.txt"), false, true);
        let missing = lines(&root.join("missing"), false, true);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(text, (vec!["one".to_string(), "two".to_string()], true));
        assert!(!bin.1 && bin.0.len() == 1);
        assert_eq!(dir.0, ["sub/", "a.txt"]);
        assert_eq!(many.0.len(), MAX_LINES);
        assert!(!missing.1 && missing.0[0].starts_with("読めません"));
    }
}
