//! 変更のdiffとcommitの内容を新しいtabに表示する。diffはNeovim標準のdiff modeを使うため、
//! `]c`・`[c`・`do`・`dp`などがそのまま使える。比較用のbufferは読み取り専用で、`q`でtabを閉じる。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::nvim::{self, Buffer, Error, Keymap, Result, Scope, call_function, set_option};

use super::git::model::{Change, Side, diff_sides};

fn exec(cmd: &str) -> Result<()> {
    nvim::exec(cmd)
}

fn fail(message: String) -> Error {
    Error::new(message)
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
    let existing = call_function::<i64>("bufnr", [name.into()])?;
    if existing > 0 {
        exec(&format!("silent! bwipeout! {existing}"))?;
    }
    let buf = Buffer::create(false, true)?;
    buf.set_name(name)?;
    buf.set_lines(lines)?;
    let opts = Scope::Buf(buf);
    set_option("modifiable", false, opts)?;
    set_option("bufhidden", "wipe", opts)?;
    if !filetype.is_empty() {
        set_option("filetype", filetype, opts)?;
    }
    let keymap = Keymap::new().noremap().silent().nowait();
    buf.set_keymap("n", "q", "<cmd>silent! tabclose<cr>", &keymap)?;
    Ok(buf)
}

/// pathの拡張子などからfiletypeを推定する（比較用bufferにも色を付けるため）。
fn filetype_of(path: &str) -> String {
    call_function::<String>(
        "luaeval",
        [
            "vim.filetype.match({ filename = _A }) or ''".into(),
            path.into(),
        ],
    )
    .unwrap_or_default()
}

/// 片側を今のwindowに表示し、diffに加える。
fn show_side(root: &Path, side: &Side, path: &str, filetype: &str) -> Result<()> {
    match side {
        Side::Empty => {
            let buf = scratch(&format!("harness://なし/{path}"), Vec::new(), filetype)?;
            buf.set_current()?;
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
            buf.set_current()?;
        }
        Side::File(file) => {
            let escaped = call_function::<String>(
                "fnameescape",
                [file.to_string_lossy().into_owned().into()],
            )?;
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
            call_function::<String>("fnameescape", [file.to_string_lossy().into_owned().into()])?;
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
    buf.set_current()?;
    Ok(buf)
}

/// diffの片側。`lines`が`None`ならその側には存在しない（追加・削除）。
pub struct Pane<'a> {
    pub label: &'a str,
    pub path: &'a str,
    pub lines: Option<Vec<String>>,
}

/// 取り出した内容どうしを新しいtabで左右に並べてdiffにする。`name`はbuffer名の接頭辞。
/// filetypeは変更後のpathから推定する。左右のbufferを返す。
pub fn show_pair(name: &str, before: Pane, after: Pane) -> Result<(Buffer, Buffer)> {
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
    left.set_current()?;
    exec("diffthis")?;
    exec("rightbelow vsplit")?;
    right.set_current()?;
    exec("diffthis")?;
    Ok((left, right))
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
    buf.set_current()?;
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
