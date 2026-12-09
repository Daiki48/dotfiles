//! 変更のdiffとcommitの内容を新しいtabに表示する。diffはNeovim標準のdiff modeを使うため、
//! `]c`・`[c`・`do`・`dp`などがそのまま使える。比較用のbufferは読み取り専用で、`q`でtabを閉じる。

use std::path::{Path, PathBuf};
use std::process::Command;

use nvim_oxi::api::opts::{ExecOpts, OptionOpts, SetKeymapOpts};
use nvim_oxi::api::types::Mode;
use nvim_oxi::api::{self, Buffer};
use nvim_oxi::{Error, Result};

use super::git::model::{Change, Side, diff_sides};

fn exec(cmd: &str) -> Result<()> {
    api::exec2(cmd, &ExecOpts::builder().build())?;
    Ok(())
}

fn fail(message: String) -> Error {
    Error::Api(api::Error::Other(message))
}

/// `git show`の出力を行に分ける。エージェントの操作と競合しないよう`index.lock`を取らない。
fn git_show(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("show")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|err| fail(format!("gitを実行できません: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("git showが失敗しました");
        return Err(fail(first.to_string()));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// 読み取り専用のbufferを作る。同じ名前のbufferがあれば作り直す。
fn scratch(name: &str, lines: Vec<String>, filetype: &str) -> Result<Buffer> {
    let existing = api::call_function::<_, i64>("bufnr", (name,))?;
    if existing > 0 {
        exec(&format!("silent! bwipeout! {existing}"))?;
    }
    let mut buf = api::create_buf(false, true)?;
    buf.set_name(name)?;
    buf.set_lines(.., true, lines)?;
    let opts = OptionOpts::builder().buffer(buf.clone()).build();
    api::set_option_value("modifiable", false, &opts)?;
    api::set_option_value("bufhidden", "wipe", &opts)?;
    if !filetype.is_empty() {
        api::set_option_value("filetype", filetype, &opts)?;
    }
    let keymap = SetKeymapOpts::builder()
        .noremap(true)
        .silent(true)
        .nowait(true)
        .build();
    buf.set_keymap(Mode::Normal, "q", "<cmd>silent! tabclose<cr>", &keymap)?;
    Ok(buf)
}

/// pathの拡張子などからfiletypeを推定する（比較用bufferにも色を付けるため）。
fn filetype_of(path: &str) -> String {
    api::call_function::<_, String>(
        "luaeval",
        ("vim.filetype.match({ filename = _A }) or ''", path),
    )
    .unwrap_or_default()
}

/// 片側を今のwindowに表示し、diffに加える。
fn show_side(root: &Path, side: &Side, path: &str, filetype: &str) -> Result<()> {
    match side {
        Side::Empty => {
            let buf = scratch(&format!("harness://なし/{path}"), Vec::new(), filetype)?;
            api::set_current_buf(&buf)?;
        }
        Side::Rev(rev) => {
            let label = match rev.split_once(':') {
                Some(("", _)) => "index",
                Some((head, _)) => head,
                None => rev.as_str(),
            };
            let buf = scratch(
                &format!("harness://{label}/{path}"),
                git_show(root, &[rev])?,
                filetype,
            )?;
            api::set_current_buf(&buf)?;
        }
        Side::File(file) => {
            let escaped =
                api::call_function::<_, String>("fnameescape", (file.to_string_lossy().as_ref(),))?;
            exec(&format!("edit {escaped}"))?;
        }
    }
    exec("diffthis")
}

/// リポジトリ直下を、ファイルのpathと相対pathから求める。
fn repo_root(file: &Path, relative: &str) -> PathBuf {
    let depth = Path::new(relative).components().count();
    file.ancestors()
        .nth(depth)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// 変更を新しいtabに表示する。diffにできない変更（untracked・conflict）はファイルを開く。
pub fn show_change(file: &Path, change: &Change) -> Result<()> {
    let root = repo_root(file, &change.path);
    let Some((before, after)) = diff_sides(&root, change) else {
        let escaped =
            api::call_function::<_, String>("fnameescape", (file.to_string_lossy().as_ref(),))?;
        return exec(&format!("tabedit {escaped}"));
    };
    // 先に左側の内容を取り出し、失敗したらtabを作らない。
    let filetype = filetype_of(&change.path);
    exec("tab split")?;
    let shown = (|| {
        show_side(&root, &before, &change.path, &filetype)?;
        exec("rightbelow vsplit")?;
        show_side(&root, &after, &change.path, &filetype)
    })();
    if shown.is_err() {
        exec("silent! tabclose")?;
    }
    shown
}

/// 行を読み取り専用bufferとして新しいtabに表示し、そのbufferを返す。`q`でtabを閉じる。
pub fn show_text(name: &str, lines: Vec<String>, filetype: &str) -> Result<Buffer> {
    let buf = scratch(name, lines, filetype)?;
    exec("tab split")?;
    api::set_current_buf(&buf)?;
    Ok(buf)
}

/// diffの片側。`lines`が`None`ならその側には存在しない（追加・削除）。
pub struct Pane<'a> {
    pub label: &'a str,
    pub path: &'a str,
    pub lines: Option<Vec<String>>,
}

/// 取り出した内容どうしを新しいtabで左右に並べてdiffにする。`name`はbuffer名の接頭辞。
/// filetypeは変更後のpathから推定する。
pub fn show_pair(name: &str, before: Pane, after: Pane) -> Result<()> {
    let filetype = filetype_of(after.path);
    let side = |pane: Pane| {
        let label = if pane.lines.is_some() {
            pane.label
        } else {
            "なし"
        };
        scratch(
            &format!("{name}/{label}/{}", pane.path),
            pane.lines.unwrap_or_default(),
            &filetype,
        )
    };
    let left = side(before)?;
    let right = side(after)?;
    exec("tab split")?;
    api::set_current_buf(&left)?;
    exec("diffthis")?;
    exec("rightbelow vsplit")?;
    api::set_current_buf(&right)?;
    exec("diffthis")
}

/// commitの内容（統計とpatch）を新しいtabに表示する。
pub fn show_commit(cwd: &Path, sha: &str) -> Result<()> {
    let lines = git_show(
        cwd,
        &["--stat", "--patch", "--format=fuller", "--no-color", sha],
    )?;
    let short = &sha[..sha.len().min(7)];
    let buf = scratch(&format!("harness://commit/{short}"), lines, "git")?;
    exec("tab split")?;
    api::set_current_buf(&buf)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_root_strips_relative_components() {
        assert_eq!(
            repo_root(Path::new("/work/repo/src/a.rs"), "src/a.rs"),
            PathBuf::from("/work/repo")
        );
        assert_eq!(
            repo_root(Path::new("/work/repo/a.rs"), "a.rs"),
            PathBuf::from("/work/repo")
        );
    }
}
