//! `:w`で、編集されたディレクトリbufferをまとめてファイル操作へ反映する。
//!
//! 計画を確認画面に出し、`y`か`<CR>`で実行する。移動の前後にLSPへ`workspace/willRenameFiles`・
//! `workspace/didRenameFiles`を送り、開いているbufferの名前を移動先へ追従させる。

use std::fs;
use std::path::{Path, PathBuf};

use crate::nvim::{
    Buffer, Result, Scope, Value, Window, api, call_function, create_namespace, dict, echo,
    echo_err, exec, get_option, set_option,
};

use super::plan::{self, Action, Edited};
use super::{dir_of, is_modified, ops, original_ids, render, source, url};

const CONFIRM_NS: &str = "nvim_config_filer_confirm";

/// LSPへ移動を知らせる。`_A[1]`は`willRename`か`didRename`、`_A[2]`は`{ from, to, dir }`の列。
/// サーバーが登録したfilterに合うファイルだけを送り、`willRename`の編集はbufferへ適用する
/// （保存はしない）。
const LSP_RENAME: &str = r#"(function(kind, renames)
  local function matches(filters, path, is_dir)
    for _, f in ipairs(filters or {}) do
      local p = f.pattern or {}
      local scheme_ok = f.scheme == nil or f.scheme == "file"
      local kind_ok = p.matches == nil or (p.matches == "folder") == is_dir
      if scheme_ok and kind_ok and p.glob then
        local glob, target = p.glob, path
        if p.options and p.options.ignoreCase then
          glob, target = glob:lower(), target:lower()
        end
        if vim.glob.to_lpeg(glob):match(target) then
          return true
        end
      end
    end
    return false
  end
  for _, client in ipairs(vim.lsp.get_clients()) do
    local ops = vim.tbl_get(client.server_capabilities or {}, "workspace", "fileOperations", kind)
    if ops then
      local files = {}
      for _, r in ipairs(renames) do
        if matches(ops.filters, r.from, r.dir) then
          files[#files + 1] = { oldUri = vim.uri_from_fname(r.from), newUri = vim.uri_from_fname(r.to) }
        end
      end
      if #files > 0 then
        if kind == "willRename" then
          local resp = client:request_sync("workspace/willRenameFiles", { files = files }, 1000, 0)
          if resp and resp.result then
            vim.lsp.util.apply_workspace_edit(resp.result, client.offset_encoding)
          end
        else
          client:notify("workspace/didRenameFiles", { files = files })
        end
      end
    end
  end
end)(_A[1], _A[2])"#;

fn is_loaded(buf: Buffer) -> bool {
    api("nvim_buf_is_loaded", [buf.into()]).unwrap_or(false)
}

/// 読み込まれているディレクトリbuffer。
fn filer_buffers() -> Vec<(Buffer, PathBuf)> {
    Buffer::list()
        .into_iter()
        .filter(|&buf| is_loaded(buf))
        .filter_map(|buf| Some((buf, dir_of(&buf.name().ok()?)?)))
        .collect()
}

/// `BufWriteCmd`の入口。
pub fn save() -> Result<()> {
    let current = Buffer::current();
    let targets: Vec<(Buffer, PathBuf)> = filer_buffers()
        .into_iter()
        .filter(|(buf, _)| *buf == current || is_modified(*buf))
        .collect();
    let mut snapshots = Vec::new();
    for (buf, dir) in &targets {
        snapshots.push((dir.clone(), original_ids(*buf), buf.lines()?));
    }
    let edited: Vec<Edited> = snapshots
        .iter()
        .map(|(dir, original, lines)| Edited {
            dir,
            original,
            lines,
        })
        .collect();
    let actions = match plan::plan(&edited, &source, &|p| fs::symlink_metadata(p).is_ok()) {
        Ok(actions) => actions,
        Err(message) => {
            echo_err(&format!("Filer: {message}"));
            return Ok(());
        }
    };
    if actions.is_empty() {
        // 空行を足しただけなどの変更は、描き直して元の一覧に戻す。
        for (buf, _) in &targets {
            render(*buf)?;
        }
        return Ok(());
    }
    if !confirm(&actions)? {
        echo("Filer: 取り消しました（編集は残っています）");
        return Ok(());
    }

    let moves: Vec<(PathBuf, PathBuf, bool)> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Move { from, to, dir } => Some((from.clone(), to.clone(), *dir)),
            _ => None,
        })
        .collect();
    notify_lsp("willRename", &moves);

    let mut done = Vec::new();
    let mut failure = None;
    for action in &actions {
        match ops::apply(action) {
            Ok(()) => done.push(action.clone()),
            Err(err) => {
                failure = Some(format!("{}: {err}", describe(action)));
                break;
            }
        }
    }
    for action in &done {
        follow(action)?;
    }
    let moved: Vec<(PathBuf, PathBuf, bool)> = done
        .iter()
        .filter_map(|a| match a {
            Action::Move { from, to, dir } => Some((from.clone(), to.clone(), *dir)),
            _ => None,
        })
        .collect();
    notify_lsp("didRename", &moved);

    // 反映した（または途中で止まった）状態を描き直す。
    for (buf, dir) in filer_buffers() {
        if dir.is_dir() && (targets.iter().any(|(b, _)| *b == buf) || !is_modified(buf)) {
            render(buf)?;
        }
    }
    match failure {
        Some(message) => echo_err(&format!(
            "Filer: 途中で止めました（{}件を実行済み）: {message}",
            done.len()
        )),
        None => echo(&format!("Filer: {}件を実行しました", done.len())),
    }
    Ok(())
}

fn notify_lsp(kind: &str, moves: &[(PathBuf, PathBuf, bool)]) {
    if moves.is_empty() {
        return;
    }
    let renames: Vec<Value> = moves
        .iter()
        .map(|(from, to, dir)| {
            dict([
                ("from", from.to_string_lossy().into_owned().into()),
                ("to", to.to_string_lossy().into_owned().into()),
                ("dir", (*dir).into()),
            ])
        })
        .collect();
    let args = Value::List(vec![kind.into(), Value::List(renames)]);
    // LSPの失敗でファイル操作は止めない。
    if let Err(err) = call_function::<Value>("luaeval", [LSP_RENAME.into(), args]) {
        echo_err(&format!("Filer: LSPへの通知に失敗しました: {err}"));
    }
}

/// `path`が`base`かその中なら、`base`からの残りを返す。
fn under<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    path.strip_prefix(base).ok()
}

/// `base`に`rest`を足す。`rest`が空なら`base`のまま（`join("")`は末尾に`/`を足すため）。
fn rejoin(base: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rest)
    }
}

/// 実行した操作に合わせて、開いているbufferを追従させる。
fn follow(action: &Action) -> Result<()> {
    match action {
        Action::Move { from, to, .. } => {
            for buf in Buffer::list() {
                let name = buf.name()?;
                if let Some(dir) = dir_of(&name) {
                    if let Some(rest) = under(&dir, from) {
                        rename_buffer(buf, &name, &url(&rejoin(to, rest)))?;
                    }
                } else if let Some(rest) = under(Path::new(&name), from) {
                    let new = rejoin(to, rest).to_string_lossy().into_owned();
                    // 開いたときと同じく、cwdからの相対パスで表示する。
                    let shown: String =
                        call_function("fnamemodify", [new.as_str().into(), ":.".into()])
                            .unwrap_or(new);
                    rename_buffer(buf, &name, &shown)?;
                    if is_loaded(buf) && !is_modified(buf) {
                        // 新しい名前のファイルとして読み直す（`:w`で上書き確認が出ないように）。
                        call_function::<Value>(
                            "luaeval",
                            [
                                "vim.api.nvim_buf_call(_A, function() vim.cmd('silent! edit!') end)"
                                    .into(),
                                buf.into(),
                            ],
                        )?;
                    }
                }
            }
        }
        Action::Delete { path, dir: true } => {
            // 消したディレクトリのbufferは、表示されていなければ消す。
            for (buf, dir) in filer_buffers() {
                let shown: i64 = call_function("bufwinid", [buf.into()])?;
                if under(&dir, path).is_some() && shown == -1 {
                    api::<()>(
                        "nvim_buf_delete",
                        [buf.into(), dict([("force", true.into())])],
                    )?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// bufferの名前を変える。古い名前で残る代わりのbufferは消す。
fn rename_buffer(buf: Buffer, old: &str, new: &str) -> Result<()> {
    buf.set_name(new)?;
    let leftover: i64 = call_function("bufnr", [format!("^{}$", escape_pattern(old)).into()])?;
    if leftover > 0
        && let Ok(handle) = i32::try_from(leftover)
        && Buffer::from(handle) != buf
    {
        let leftover = Buffer::from(handle);
        if !is_loaded(leftover) {
            api::<()>(
                "nvim_buf_delete",
                [leftover.into(), dict([("force", true.into())])],
            )?;
        }
    }
    Ok(())
}

/// `bufnr()`のパターンで特別な意味を持つ文字を逃がす。
fn escape_pattern(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if "\\.*~[]^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn display(path: &Path, dir: bool) -> String {
    let shown: String = call_function(
        "fnamemodify",
        [path.to_string_lossy().into_owned().into(), ":~:.".into()],
    )
    .unwrap_or_else(|_| path.to_string_lossy().into_owned());
    if dir { format!("{shown}/") } else { shown }
}

/// 確認画面と結果のメッセージに使う、操作の説明。
fn describe(action: &Action) -> String {
    let (label, text) = label_and_text(action);
    format!("{label} {text}")
}

fn label_and_text(action: &Action) -> (&'static str, String) {
    match action {
        Action::Create { path, dir } => ("作成", display(path, *dir)),
        Action::Delete { path, dir } => ("削除", display(path, *dir)),
        Action::Move { from, to, dir } => (
            "移動",
            format!("{} → {}", display(from, *dir), display(to, *dir)),
        ),
        Action::Copy { from, to, dir } => (
            "複製",
            format!("{} → {}", display(from, *dir), display(to, *dir)),
        ),
    }
}

fn label_hl(action: &Action) -> &'static str {
    match action {
        Action::Create { .. } => "DiagnosticOk",
        Action::Delete { .. } => "DiagnosticError",
        Action::Move { .. } => "DiagnosticWarn",
        Action::Copy { .. } => "DiagnosticInfo",
    }
}

/// 計画をfloatに出し、`y`・`<CR>`で実行、`n`・`q`・`<Esc>`で取り消す。
fn confirm(actions: &[Action]) -> Result<bool> {
    let lines: Vec<(String, &Action)> = actions
        .iter()
        .map(|a| {
            let (label, text) = label_and_text(a);
            (format!(" {label}  {text} "), a)
        })
        .collect();
    let columns: i64 = get_option("columns", Scope::Default)?;
    let rows: i64 = get_option("lines", Scope::Default)?;
    let widest = lines
        .iter()
        .map(|(l, _)| call_function::<i64>("strdisplaywidth", [l.as_str().into()]).unwrap_or(0))
        .max()
        .unwrap_or(0);
    let width = widest.max(30).min(columns - 4).max(1);
    let height = i64::try_from(lines.len())
        .unwrap_or(i64::MAX)
        .min(rows - 6)
        .max(1);

    let buf = Buffer::create(false, true)?;
    set_option("bufhidden", "wipe", Scope::Buf(buf))?;
    buf.set_lines(lines.iter().map(|(l, _)| l.clone()).collect())?;
    let ns = create_namespace(CONFIRM_NS)?;
    for (row, (line, action)) in lines.iter().enumerate() {
        // 先頭の空白の後の、ラベルの部分に色を付ける。
        let label_end = line.char_indices().nth(3).map_or(line.len(), |(i, _)| i);
        buf.set_extmark(
            ns,
            row,
            1,
            dict([
                ("end_col", label_end.into()),
                ("hl_group", label_hl(action).into()),
            ]),
        )?;
    }
    set_option("modifiable", false, Scope::Buf(buf))?;
    let win = Window::open(
        buf,
        false,
        dict([
            ("relative", "editor".into()),
            ("row", ((rows - height) / 2 - 1).max(0).into()),
            ("col", ((columns - width) / 2 - 1).max(0).into()),
            ("width", width.into()),
            ("height", height.into()),
            ("style", "minimal".into()),
            ("border", "rounded".into()),
            ("title", " ファイル操作の確認 ".into()),
            ("title_pos", "center".into()),
            ("footer", " [y] 実行  [n] 取り消し ".into()),
            ("footer_pos", "center".into()),
        ]),
    )?;
    let answer = (|| -> Result<bool> {
        exec("redraw")?;
        loop {
            let key: String = call_function("getcharstr", [])?;
            match key.as_str() {
                "y" | "Y" | "\r" => return Ok(true),
                "n" | "N" | "q" | "\u{1b}" | "\u{3}" => return Ok(false),
                _ => {}
            }
        }
    })();
    if win.is_valid() {
        let _ = win.close();
    }
    // `<C-c>`などでgetcharstrが失敗しても、実行はしない。
    Ok(answer.unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_and_escape_pattern() {
        assert_eq!(
            under(Path::new("/a/b/c"), Path::new("/a/b")),
            Some(Path::new("c"))
        );
        assert_eq!(
            under(Path::new("/a/b"), Path::new("/a/b")),
            Some(Path::new(""))
        );
        assert_eq!(under(Path::new("/a/bc"), Path::new("/a/b")), None);
        assert_eq!(escape_pattern("/x/a.b*[1]~"), "/x/a\\.b\\*\\[1\\]\\~");
        assert_eq!(
            rejoin(Path::new("/a/b.rs"), Path::new("")),
            Path::new("/a/b.rs")
        );
        assert_eq!(
            rejoin(Path::new("/a"), Path::new("b/c")),
            Path::new("/a/b/c")
        );
        assert!(
            !rejoin(Path::new("/a/b.rs"), Path::new(""))
                .to_string_lossy()
                .ends_with('/')
        );
    }
}
