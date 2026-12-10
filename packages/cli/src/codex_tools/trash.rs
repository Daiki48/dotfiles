//! `codex-trash`: 削除せずにゴミ箱へ退避する。物理削除は人が`empty --yes`で行う。
//!
//! repository内のpathは、そのrepositoryの主checkout直下の`.codex-trash/`へ移す
//! （worktreeを消しても退避物が残るように、worktreeではなく主checkoutに置く）。
//! 主checkoutが分からないrepositoryや、Docker buildの除外が無いrepository、
//! repository外のpathは共通の`$XDG_DATA_HOME/codex-trash/`（既定は`~/.local/share`）へ移す。
//! 退避1件ごとに`<日時>-<番号>/`を作り、`data/`に本体、`manifest.json`に元のpathなどを書く。
//!
//! gitの管理情報（`.git`とその中、bare repository）と、worktree・submoduleを含むdirectoryは
//! 動かすとrepositoryが壊れるので拒否する。

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::agent_guard;

type Result<T> = std::result::Result<T, String>;

const USAGE: &str = "usage:\n  codex-trash put [--reason <理由>] <path>...\n  codex-trash list\n  codex-trash restore <id>...\n  codex-trash empty [--yes] (--all | <id>...)\n\n\
put: 削除せずにゴミ箱へ移す。repository内は主checkoutの.codex-trash/、外は共通の場所へ。\n\
list: 退避した物の一覧（id、日時、エージェント、元のpath、理由）。\n\
restore: 元の場所が空いていれば戻す。\n\
empty: 物理削除する。--yesが無ければ対象を表示するだけ。全件は--allで指定する。";

const REPO_TRASH: &str = ".codex-trash";
const MANIFEST: &str = "manifest.json";
const DATA: &str = "data";
/// 共通の場所に置く、repositoryのゴミ箱の一覧。
const ROOTS: &str = "roots";

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn entrypoint<I>(args: I) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<String> = match args
        .into_iter()
        .map(|arg| arg.into_string())
        .collect::<std::result::Result<_, _>>()
    {
        Ok(args) => args,
        Err(_) => {
            eprintln!("codex-trash: 引数をUTF-8として読めません");
            return 2;
        }
    };
    let Some((command, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    let result = global_root().and_then(|global| match command.as_str() {
        "put" => put_command(&global, rest),
        "list" if rest.is_empty() => list_command(&global),
        "restore" if !rest.is_empty() => restore_command(&global, rest),
        "empty" => empty_command(&global, rest),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(format!("不明な操作です\n{USAGE}")),
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("codex-trash: {error}");
            1
        }
    }
}

fn global_root() -> Result<PathBuf> {
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        && data.is_absolute()
    {
        return Ok(data.join("codex-trash"));
    }
    home::home_dir()
        .map(|home| home.join(".local/share/codex-trash"))
        .ok_or_else(|| "homeを特定できません".into())
}

fn put_command(global: &Path, args: &[String]) -> Result<()> {
    let mut reason = String::new();
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--reason" => {
                reason = iter.next().ok_or("--reasonに値がありません")?.clone();
            }
            "--" => paths.extend(iter.by_ref().cloned()),
            _ => paths.push(arg.clone()),
        }
    }
    if paths.is_empty() {
        return Err(format!("退避するpathがありません\n{USAGE}"));
    }
    let cwd = std::env::current_dir().map_err(|e| format!("current directoryを読めません: {e}"))?;
    let home = home::home_dir().ok_or("homeを特定できません")?;
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    for (entry, source) in put_all(global, &home, &cwd, &paths, &reason)? {
        println!("{}\t{}", entry.display(), source.display());
    }
    Ok(())
}

/// すべてのpathを検査してから順に退避する。検査で1つでも拒否なら何も動かさない。
/// 移す途中で失敗したら、それまでに移した分をエラーに添える。
fn put_all(
    global: &Path,
    home: &Path,
    cwd: &Path,
    paths: &[&str],
    reason: &str,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let plans = paths
        .iter()
        .map(|path| plan(global, home, cwd, path))
        .collect::<Result<Vec<_>>>()?;
    for (i, a) in plans.iter().enumerate() {
        for b in &plans[i + 1..] {
            if a.source.starts_with(&b.source) || b.source.starts_with(&a.source) {
                return Err(format!(
                    "{}と{}が重なっています",
                    a.source.display(),
                    b.source.display()
                ));
            }
        }
    }
    let mut moved = Vec::new();
    for plan in &plans {
        match put(plan, reason, cwd) {
            Ok(entry) => moved.push((entry, plan.source.clone())),
            Err(error) if moved.is_empty() => return Err(error),
            Err(error) => {
                let done: Vec<String> = moved
                    .iter()
                    .map(|(_, source)| source.display().to_string())
                    .collect();
                return Err(format!(
                    "{error}\n次の{}件は退避済みです（codex-trash listで確認）:\n{}",
                    done.len(),
                    done.join("\n")
                ));
            }
        }
    }
    Ok(moved)
}

/// 1つのpathを退避する計画。
#[derive(Debug)]
struct Plan {
    source: PathBuf,
    root: PathBuf,
    /// repository内なら、ゴミ箱を無視させるexclude file。
    exclude: Option<PathBuf>,
    global: PathBuf,
}

fn plan(global: &Path, home: &Path, cwd: &Path, raw: &str) -> Result<Plan> {
    // `..`はsymlinkの先で解釈するshellと結果が変わるので受け付けない。
    if Path::new(raw)
        .components()
        .any(|c| c == Component::ParentDir)
    {
        return Err(format!("{raw}: `..`を含まないpathで指定してください"));
    }
    let source: PathBuf = cwd
        .join(raw)
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    fs::symlink_metadata(&source).map_err(|e| format!("{}: 読めません: {e}", source.display()))?;
    let parent = source
        .parent()
        .filter(|_| source.file_name().is_some())
        .ok_or_else(|| format!("{}: rootは退避できません", source.display()))?;
    // 親はsymlinkを解決して比べる（本体はsymlinkならsymlinkのまま動かす）。
    let real_parent =
        fs::canonicalize(parent).map_err(|e| format!("{}: 読めません: {e}", parent.display()))?;
    let real = real_parent.join(source.file_name().unwrap_or_default());
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    if home.starts_with(&real) {
        return Err(format!("{}: homeとその上は退避できません", real.display()));
    }
    if real.components().any(|c| c.as_os_str() == ".git")
        || inside_git_dir(&real_parent)
        || (real.is_dir() && !real.is_symlink() && inside_git_dir(&real))
    {
        return Err(format!("{}: gitの管理情報は退避できません", real.display()));
    }
    if !real.is_symlink() && real.is_dir() {
        nested_checkouts(&real)?;
    }
    let repository = repository_of(&real_parent);
    let (root, exclude) = match &repository {
        Some(repo) => {
            if repo.top.starts_with(&real) || real.starts_with(&repo.common) {
                return Err(format!(
                    "{}: repository全体・gitの管理情報は退避できません",
                    real.display()
                ));
            }
            match &repo.main {
                Some(main) if docker_ignores_trash(main) => (
                    main.join(REPO_TRASH),
                    Some(repo.common.join("info/exclude")),
                ),
                _ => (global.to_path_buf(), None),
            }
        }
        None => (global.to_path_buf(), None),
    };
    fs::create_dir_all(global).map_err(|e| format!("{}: 作れません: {e}", global.display()))?;
    let global_real = fs::canonicalize(global).unwrap_or_else(|_| global.to_path_buf());
    for trash in [&root, &global_real] {
        if real.starts_with(trash) || trash.starts_with(&real) {
            return Err(format!(
                "{}: ゴミ箱とそれを含むpathは退避できません",
                real.display()
            ));
        }
    }
    Ok(Plan {
        source: real,
        root,
        exclude,
        global: global.to_path_buf(),
    })
}

fn git(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8(output.stdout).ok()
}

/// `directory`がgit directory（`.git`の中やbare repository）の中か。
fn inside_git_dir(directory: &Path) -> bool {
    git(directory, &["rev-parse", "--is-inside-git-dir"]).is_some_and(|out| out.trim() == "true")
}

/// directoryの下に、動かすと登録が壊れるcheckout（worktree・submodule、
/// linked worktreeを持つrepository）があれば拒否する。symlinkは辿らない。
fn nested_checkouts(directory: &Path) -> Result<()> {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(children) = fs::read_dir(&current) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            let Ok(kind) = child.file_type() else {
                continue;
            };
            if child.file_name() == ".git" {
                let linked = kind.is_file()
                    || fs::read_dir(path.join("worktrees"))
                        .is_ok_and(|mut entries| entries.next().is_some());
                if linked {
                    return Err(format!(
                        "{}: worktree・submoduleを含むdirectoryは退避できません（`git worktree remove`などで片付けてください）",
                        current.display()
                    ));
                }
            } else if kind.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

/// Docker buildの対象になり得るrepositoryでは、`.dockerignore`がゴミ箱を除外しているか。
/// 下位directoryのDockerfileや`<名前>.dockerignore`もあれば、判定できないので除外なしとみなす。
fn docker_ignores_trash(main: &Path) -> bool {
    let is_docker = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
        name.starts_with("dockerfile")
            || name.starts_with("containerfile")
            || name.ends_with(".dockerignore")
            || (name.contains("compose") && (name.ends_with(".yml") || name.ends_with(".yaml")))
    };
    let tracked = git(main, &["ls-files"]).unwrap_or_default();
    let root: Vec<String> = fs::read_dir(main)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let found: Vec<&str> = tracked
        .lines()
        .chain(root.iter().map(String::as_str))
        .filter(|path| is_docker(path))
        .collect();
    if found.is_empty() {
        return true;
    }
    // 除外を確かめられるのは、直下の`.dockerignore`だけで、否定patternが無い場合に限る。
    if found
        .iter()
        .any(|path| path.ends_with(".dockerignore") && *path != ".dockerignore")
    {
        return false;
    }
    fs::read_to_string(main.join(".dockerignore")).is_ok_and(|text| {
        !text.lines().any(|line| line.trim_start().starts_with('!'))
            && text
                .lines()
                .any(|line| line.trim().trim_matches('/') == REPO_TRASH)
    })
}

struct Repository {
    /// pathを含むcheckout（worktreeならそのworktree）。
    top: PathBuf,
    /// 共通のgit directory。
    common: PathBuf,
    /// 主checkout。bareや`--separate-git-dir`では分からない。
    main: Option<PathBuf>,
}

fn repository_of(directory: &Path) -> Option<Repository> {
    let text = git(
        directory,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
    )?;
    let mut lines = text.lines();
    let top = fs::canonicalize(lines.next()?).ok()?;
    let common = fs::canonicalize(lines.next()?).ok()?;
    let main = common
        .parent()
        .filter(|_| common.file_name() == Some(".git".as_ref()))
        .map(Path::to_path_buf);
    Some(Repository { top, common, main })
}

fn put(plan: &Plan, reason: &str, cwd: &Path) -> Result<PathBuf> {
    if let Some(exclude) = &plan.exclude {
        ensure_excluded(exclude)?;
        register(&plan.global, &plan.root)?;
    }
    let entry = create_entry(&plan.root)?;
    let name = plan.source.file_name().unwrap_or_default();
    let mut manifest = json!({
        "version": 1,
        "original": plan.source.to_string_lossy(),
        "trashed_at": agent_guard::timestamp(),
        "agent": agent_guard::session_agent(),
        "reason": reason,
        "cwd": cwd.to_string_lossy(),
    });
    write_manifest(&entry, &manifest)?;
    let data = entry.join(DATA);
    fs::create_dir(&data).map_err(|e| format!("{}: 作れません: {e}", data.display()))?;
    match move_path(&plan.source, &data.join(name)) {
        Ok(Moved::Whole) => Ok(entry),
        Ok(Moved::SourceLeft(error)) => {
            // 複製は済んでいるので、退避は残す。元に残った分を知らせる。
            manifest["source_left"] = json!(error.to_string());
            write_manifest(&entry, &manifest)?;
            eprintln!(
                "codex-trash: {}: 複製は退避しましたが、元の一部を消せませんでした: {error}",
                plan.source.display()
            );
            Ok(entry)
        }
        Err(error) => {
            // `data/`には何も残っていない（複製の途中失敗は複製側で片付ける）。
            make_writable(&entry);
            let _ = fs::remove_dir_all(&entry);
            Err(format!("{}: 移せません: {error}", plan.source.display()))
        }
    }
}

fn write_manifest(entry: &Path, manifest: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
    fs::write(entry.join(MANIFEST), text + "\n")
        .map_err(|e| format!("{}: 書けません: {e}", entry.display()))
}

/// `<日時>-<番号>`のdirectoryを作る。並行して動いても重ならない。
fn create_entry(root: &Path) -> Result<PathBuf> {
    fs::create_dir_all(root).map_err(|e| format!("{}: 作れません: {e}", root.display()))?;
    let stamp: String = agent_guard::timestamp()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    loop {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let entry = root.join(format!("{stamp}-{}-{nanos:09}-{count}", std::process::id()));
        match fs::create_dir(&entry) {
            Ok(()) => return Ok(entry),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: 作れません: {e}", entry.display())),
        }
    }
}

/// gitに`.codex-trash/`を無視させる。追跡fileを変えないよう`info/exclude`へ書く。
fn ensure_excluded(exclude: &Path) -> Result<()> {
    let line = format!("/{REPO_TRASH}/");
    let current = match fs::read_to_string(exclude) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: 読めません: {e}", exclude.display())),
    };
    if current.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    if let Some(parent) = exclude.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: 作れません: {e}", parent.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exclude)
        .map_err(|e| format!("{}: 開けません: {e}", exclude.display()))?;
    let prefix = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    writeln!(file, "{prefix}{line}").map_err(|e| format!("{}: 書けません: {e}", exclude.display()))
}

/// repositoryのゴミ箱を、`list`・`empty`で見つけられるよう共通の場所に記録する。
fn register(global: &Path, root: &Path) -> Result<()> {
    fs::create_dir_all(global).map_err(|e| format!("{}: 作れません: {e}", global.display()))?;
    let path = global.join(ROOTS);
    let line = root.to_string_lossy();
    if fs::read_to_string(&path).is_ok_and(|text| text.lines().any(|l| l == line)) {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: 開けません: {e}", path.display()))?;
    writeln!(file, "{line}").map_err(|e| format!("{}: 書けません: {e}", path.display()))
}

/// 移した結果。
#[derive(Debug)]
enum Moved {
    Whole,
    /// 複製は完了したが、元の一部を消せなかった。
    SourceLeft(io::Error),
}

/// 移す先に何かあれば上書きせずに失敗する。別のfile systemなら複製してから元を消す。
fn move_path(from: &Path, to: &Path) -> io::Result<Moved> {
    match rename_noreplace(from, to) {
        Ok(()) => Ok(Moved::Whole),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => copy_then_remove(from, to),
        Err(e) => Err(e),
    }
}

fn copy_then_remove(from: &Path, to: &Path) -> io::Result<Moved> {
    copy_new(from, to)?;
    Ok(match remove(from) {
        Ok(()) => Moved::Whole,
        Err(error) => Moved::SourceLeft(error),
    })
}

#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let from_c = CString::new(from.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let to_c = CString::new(to.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: 2つのpathはNUL終端の有効な文字列で、呼び出しの間だけ使われる。
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EINVAL) {
        // RENAME_NOREPLACEに対応しないfile system。
        return rename_checked(from, to);
    }
    Err(error)
}

#[cfg(not(target_os = "linux"))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    rename_checked(from, to)
}

fn rename_checked(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    fs::rename(from, to)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `to`を新しく作って複製する（既にあれば何も作らずに失敗する）。途中で失敗したら、
/// 自分で作った分だけを消す。symlinkは辿らずにsymlinkとして複製する。
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
        #[cfg(not(unix))]
        return Err(io::Error::other("symlinkを複製できません"));
    }
    if kind.is_dir() {
        fs::create_dir(to)?;
        let filled = (|| {
            for child in fs::read_dir(from)? {
                let child = child?;
                copy_new(&child.path(), &to.join(child.file_name()))?;
            }
            fs::set_permissions(to, meta.permissions())
        })();
        if filled.is_err() {
            make_writable(to);
            let _ = fs::remove_dir_all(to);
        }
        filled
    } else if kind.is_file() {
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        let filled = (|| {
            io::copy(&mut fs::File::open(from)?, &mut output)?;
            output.set_permissions(meta.permissions())
        })();
        if filled.is_err() {
            let _ = fs::remove_file(to);
        }
        filled
    } else {
        Err(io::Error::other(format!(
            "{}: 通常のfile・directory・symlink以外は複製できません",
            from.display()
        )))
    }
}

/// 物理削除の前に、書き込みできないdirectoryを書き込めるようにする。symlinkは辿らない。
#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mut permissions = meta.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    let _ = fs::set_permissions(path, permissions);
    if let Ok(children) = fs::read_dir(path) {
        for child in children.flatten() {
            make_writable(&child.path());
        }
    }
}

#[cfg(not(unix))]
fn make_writable(_path: &Path) {}

/// 退避した1件。
struct Entry {
    path: PathBuf,
    manifest: Value,
}

impl Entry {
    fn id(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn field(&self, key: &str) -> &str {
        self.manifest[key].as_str().unwrap_or("")
    }

    fn data(&self) -> Option<PathBuf> {
        let mut children = fs::read_dir(self.path.join(DATA)).ok()?;
        children.next()?.ok().map(|child| child.path())
    }
}

fn roots(global: &Path) -> Vec<PathBuf> {
    let mut roots = vec![global.to_path_buf()];
    if let Ok(text) = fs::read_to_string(global.join(ROOTS)) {
        for line in text.lines().filter(|l| !l.is_empty()) {
            let root = PathBuf::from(line);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots
}

/// `manifest.json`のある退避だけを集める（手で置いた物や旧来の退避は対象外）。
fn entries(global: &Path) -> Vec<Entry> {
    let mut found = Vec::new();
    for root in roots(global) {
        let Ok(children) = fs::read_dir(&root) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            let Ok(text) = fs::read_to_string(path.join(MANIFEST)) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            found.push(Entry { path, manifest });
        }
    }
    found.sort_by_key(Entry::id);
    found
}

fn list_command(global: &Path) -> Result<()> {
    let entries = entries(global);
    if entries.is_empty() {
        println!("ゴミ箱は空です");
    }
    for entry in &entries {
        println!(
            "{}\t{}\t{}\t{}\t{}{}",
            entry.id(),
            entry.field("trashed_at"),
            entry.field("agent"),
            entry.field("original"),
            entry.field("reason"),
            if entry.field("source_left").is_empty() {
                ""
            } else {
                "\t元に一部残存"
            },
        );
    }
    Ok(())
}

fn select<'a>(entries: &'a [Entry], ids: &[String]) -> Result<Vec<&'a Entry>> {
    ids.iter()
        .map(|id| {
            entries
                .iter()
                .find(|entry| entry.id() == *id)
                .ok_or_else(|| format!("{id}: 見つかりません"))
        })
        .collect()
}

fn restore_command(global: &Path, ids: &[String]) -> Result<()> {
    let entries = entries(global);
    for entry in select(&entries, ids)? {
        let original = PathBuf::from(entry.field("original"));
        let data = entry
            .data()
            .ok_or_else(|| format!("{}: 中身がありません", entry.id()))?;
        match move_path(&data, &original) {
            Ok(Moved::Whole) => {
                make_writable(&entry.path);
                remove(&entry.path)
                    .map_err(|e| format!("{}: 片付けられません: {e}", entry.id()))?;
            }
            Ok(Moved::SourceLeft(error)) => eprintln!(
                "codex-trash: {}: 戻しましたが、ゴミ箱側の一部を消せませんでした: {error}",
                entry.id()
            ),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let hint = if entry.field("source_left").is_empty() {
                    ""
                } else {
                    "（退避時に元へ一部が残りました。残った分と手で統合してください）"
                };
                return Err(format!(
                    "{}: 元の場所が空いていません{hint}",
                    original.display()
                ));
            }
            Err(e) => return Err(format!("{}: 戻せません: {e}", original.display())),
        }
        println!("{}\t{}", entry.id(), original.display());
    }
    Ok(())
}

fn empty_command(global: &Path, args: &[String]) -> Result<()> {
    let yes = args.iter().any(|a| a == "--yes");
    let all = args.iter().any(|a| a == "--all");
    let ids: Vec<String> = args
        .iter()
        .filter(|a| *a != "--yes" && *a != "--all")
        .cloned()
        .collect();
    if all == !ids.is_empty() {
        return Err(format!(
            "--allか、消すidのどちらかを指定してください\n{USAGE}"
        ));
    }
    let entries = entries(global);
    let targets: Vec<&Entry> = if all {
        entries.iter().collect()
    } else {
        select(&entries, &ids)?
    };
    if targets.is_empty() {
        println!("ゴミ箱は空です");
        return Ok(());
    }
    for entry in &targets {
        if yes {
            make_writable(&entry.path);
            remove(&entry.path).map_err(|e| format!("{}: 消せません: {e}", entry.id()))?;
            println!("削除\t{}\t{}", entry.id(), entry.field("original"));
        } else {
            println!("対象\t{}\t{}", entry.id(), entry.field("original"));
        }
    }
    if !yes {
        println!("物理削除するには --yes を付けて実行してください");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "codex-trash-test-{name}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(&path).unwrap())
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            make_writable(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q", "-b", "main"]);
        git_ok(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
    }

    fn put_paths(global: &Path, home: &Path, cwd: &Path, paths: &[&str]) -> Result<Vec<PathBuf>> {
        put_all(global, home, cwd, paths, "test")
            .map(|moved| moved.into_iter().map(|(entry, _)| entry).collect())
    }

    #[test]
    fn outside_a_repository_goes_to_the_global_trash_and_restores() {
        let dir = TestDirectory::new("global");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let work = dir.0.join("work");
        fs::create_dir_all(work.join("tree/sub")).unwrap();
        fs::write(work.join("tree/sub/a.txt"), "a").unwrap();

        let entry = put_paths(&global, &home, &work, &["./tree"])
            .unwrap()
            .remove(0);
        assert!(!work.join("tree").exists());
        assert!(entry.starts_with(&global));
        assert_eq!(
            fs::read_to_string(entry.join("data/tree/sub/a.txt")).unwrap(),
            "a"
        );
        let listed = entries(&global);
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].field("original"),
            work.join("tree").to_str().unwrap()
        );
        assert_eq!(listed[0].field("reason"), "test");

        restore_command(&global, &[listed[0].id()]).unwrap();
        assert_eq!(
            fs::read_to_string(work.join("tree/sub/a.txt")).unwrap(),
            "a"
        );
        assert!(entries(&global).is_empty());
    }

    #[test]
    fn restore_never_overwrites_the_original_place() {
        let dir = TestDirectory::new("restore");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        fs::write(dir.0.join("f"), "old").unwrap();
        put_paths(&global, &home, &dir.0, &["f"]).unwrap();
        fs::write(dir.0.join("f"), "new").unwrap();
        let id = entries(&global)[0].id();
        assert!(restore_command(&global, &[id]).is_err());
        assert_eq!(fs::read_to_string(dir.0.join("f")).unwrap(), "new");
        assert_eq!(entries(&global).len(), 1);
    }

    #[test]
    fn inside_a_worktree_goes_to_the_main_checkout_and_is_excluded() {
        let dir = TestDirectory::new("repo");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let main = dir.0.join("main");
        init_repo(&main);
        let worktree = dir.0.join("wt");
        git_ok(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "w",
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(worktree.join("junk.txt"), "x").unwrap();

        let entry = put_paths(&global, &home, &worktree, &["junk.txt"])
            .unwrap()
            .remove(0);
        assert!(entry.starts_with(main.join(REPO_TRASH)));
        assert!(!worktree.join("junk.txt").exists());
        let exclude = fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.codex-trash/").count(), 1);
        // 2回目でexcludeを重ねて書かない。
        fs::write(worktree.join("junk2.txt"), "y").unwrap();
        put_paths(&global, &home, &worktree, &["junk2.txt"]).unwrap();
        let exclude = fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.codex-trash/").count(), 1);
        // 共通の場所から見つけられる。
        assert_eq!(entries(&global).len(), 2);

        // worktree・gitの管理情報・ゴミ箱自体、それらを含むdirectoryは拒否する。
        for refused in [
            ".",
            ".git",
            "../main/.git",
            "../main/.git/objects",
            "../main/.git/index",
            "../main/.codex-trash",
            "..",
        ] {
            assert!(
                put_paths(&global, &home, &worktree, &[refused]).is_err(),
                "{refused}"
            );
        }
        assert!(put_paths(&global, &home, &main.join(".git"), &["objects"]).is_err());
        assert!(put_paths(&global, &home, &main.join(".git/refs"), &["heads"]).is_err());
        // linked worktreeを持つrepository・worktreeを含むdirectory。
        assert!(put_paths(&global, &home, &dir.0, &["main"]).is_err());
        assert!(put_paths(&global, &home, &dir.0, &["wt"]).is_err());
    }

    #[test]
    fn refuses_submodules_bare_repositories_and_parent_components() {
        let dir = TestDirectory::new("git-kinds");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let outer = dir.0.join("outer");
        init_repo(&outer);
        // submoduleのcheckoutと同じく、`.git`がfileのdirectory。
        fs::create_dir_all(outer.join("sub")).unwrap();
        fs::write(outer.join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert!(put_paths(&global, &home, &outer, &["sub"]).is_err());
        assert!(put_paths(&global, &home, &outer.join("sub"), &[".git"]).is_err());

        let bare = dir.0.join("repo.git");
        git_ok(&dir.0, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        assert!(put_paths(&global, &home, &dir.0, &["repo.git"]).is_err());
        assert!(put_paths(&global, &home, &bare, &["objects"]).is_err());

        fs::create_dir_all(dir.0.join("a")).unwrap();
        fs::write(dir.0.join("x"), "x").unwrap();
        assert!(put_paths(&global, &home, &dir.0.join("a"), &["../x"]).is_err());
        assert!(dir.0.join("x").exists());

        // linked worktreeの無い、使い捨てのrepositoryは丸ごと退避できる。
        let scratch = dir.0.join("scratch");
        init_repo(&scratch);
        put_paths(&global, &home, &dir.0, &["scratch"]).unwrap();
        assert!(!scratch.exists());
    }

    #[test]
    fn docker_builds_without_ignore_use_the_global_trash() {
        let dir = TestDirectory::new("docker");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let main = dir.0.join("main");
        init_repo(&main);
        fs::write(main.join("Dockerfile"), "FROM scratch\n").unwrap();
        fs::write(main.join("a"), "a").unwrap();
        let entry = put_paths(&global, &home, &main, &["a"]).unwrap().remove(0);
        assert!(entry.starts_with(&global));
        fs::write(main.join(".dockerignore"), "target\n.codex-trash/\n").unwrap();
        fs::write(main.join("b"), "b").unwrap();
        let entry = put_paths(&global, &home, &main, &["b"]).unwrap().remove(0);
        assert!(entry.starts_with(main.join(REPO_TRASH)));
        // 否定patternがあれば、除外を確かめられない。
        fs::write(
            main.join(".dockerignore"),
            ".codex-trash/\n!.codex-trash/keep\n",
        )
        .unwrap();
        fs::write(main.join("c"), "c").unwrap();
        let entry = put_paths(&global, &home, &main, &["c"]).unwrap().remove(0);
        assert!(entry.starts_with(&global));

        // 下位directoryにだけDockerfileがあるrepository。
        let nested = dir.0.join("nested");
        init_repo(&nested);
        fs::create_dir_all(nested.join("docker")).unwrap();
        fs::write(nested.join("docker/Dockerfile"), "FROM scratch\n").unwrap();
        git_ok(&nested, &["add", "docker/Dockerfile"]);
        fs::write(nested.join("d"), "d").unwrap();
        let entry = put_paths(&global, &home, &nested, &["d"])
            .unwrap()
            .remove(0);
        assert!(entry.starts_with(&global));
    }

    #[test]
    fn refuses_home_overlaps_and_missing_paths_without_moving_anything() {
        let dir = TestDirectory::new("refuse");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        fs::create_dir_all(home.join("keep/inner")).unwrap();
        // 1件でも拒否なら、ほかも動かさない。
        assert!(put_paths(&global, &home, &home, &["keep", "missing"]).is_err());
        assert!(put_paths(&global, &home, &home, &["keep", "keep/inner"]).is_err());
        assert!(put_paths(&global, &home, &home, &["keep", "keep"]).is_err());
        assert!(home.join("keep/inner").exists());
        assert!(put_paths(&global, &home, &home, &["."]).is_err());
        assert!(put_paths(&global, &home, &dir.0, &["home"]).is_err());
        assert!(put_paths(&global, &home, &dir.0, &["global"]).is_err());
    }

    #[test]
    fn empty_needs_all_or_ids_and_yes() {
        let dir = TestDirectory::new("empty");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let work = dir.0.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a"), "a").unwrap();
        fs::write(work.join("b"), "b").unwrap();
        put_paths(&global, &home, &work, &["a", "b"]).unwrap();
        let ids: Vec<String> = entries(&global).iter().map(Entry::id).collect();
        assert_eq!(ids.len(), 2);

        assert!(empty_command(&global, &["--yes".into()]).is_err());
        assert!(empty_command(&global, &["--all".into(), ids[0].clone()]).is_err());
        empty_command(&global, &["--all".into()]).unwrap();
        assert_eq!(entries(&global).len(), 2);
        empty_command(&global, &["--yes".into(), ids[0].clone()]).unwrap();
        let left: Vec<String> = entries(&global).iter().map(Entry::id).collect();
        assert_eq!(left, vec![ids[1].clone()]);
        assert!(empty_command(&global, &["--yes".into(), "nope".into()]).is_err());
        empty_command(&global, &["--yes".into(), "--all".into()]).unwrap();
        assert!(entries(&global).is_empty());
    }

    #[test]
    fn copy_new_keeps_symlinks_and_never_overwrites() {
        let dir = TestDirectory::new("copy");
        let from = dir.0.join("from");
        fs::create_dir_all(from.join("d")).unwrap();
        fs::write(from.join("d/f"), "f").unwrap();
        std::os::unix::fs::symlink("/nonexistent-target", from.join("link")).unwrap();
        let to = dir.0.join("to");
        copy_new(&from, &to).unwrap();
        assert_eq!(fs::read_to_string(to.join("d/f")).unwrap(), "f");
        assert_eq!(
            fs::read_link(to.join("link")).unwrap(),
            PathBuf::from("/nonexistent-target")
        );
        // 既にある先は、上書きも削除もしない。
        let taken = dir.0.join("taken");
        fs::write(&taken, "keep").unwrap();
        assert!(copy_new(&from.join("d/f"), &taken).is_err());
        assert_eq!(fs::read_to_string(&taken).unwrap(), "keep");
        assert!(copy_new(&from, &to).is_err());
        assert_eq!(fs::read_to_string(to.join("d/f")).unwrap(), "f");
    }

    /// 別のfile systemからの移動で元の一部を消せなくても、複製は失わない。
    #[cfg(unix)]
    #[test]
    fn copy_then_remove_keeps_the_copy_when_the_source_resists_removal() {
        let dir = TestDirectory::new("partial");
        let from = dir.0.join("from");
        fs::create_dir_all(from.join("ro")).unwrap();
        fs::write(from.join("a"), "a").unwrap();
        fs::write(from.join("ro/inner"), "inner").unwrap();
        fs::set_permissions(from.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let to = dir.0.join("to");
        let moved = copy_then_remove(&from, &to).unwrap();
        assert_eq!(fs::read_to_string(to.join("a")).unwrap(), "a");
        assert_eq!(fs::read_to_string(to.join("ro/inner")).unwrap(), "inner");
        // rootで動かすと消せるので、元が残ったときだけSourceLeftを確かめる。
        if from.exists() {
            assert!(matches!(moved, Moved::SourceLeft(_)));
        }
    }
}
