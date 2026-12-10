//! `codex-trash`: 削除せずにゴミ箱へ退避する。物理削除は人が`empty --yes`で行う。
//!
//! repository内のpathは、そのrepositoryの主checkout直下の`.codex-trash/`へ移す
//! （worktreeを消しても退避物が残るように、worktreeではなく主checkoutに置く）。
//! repository外のpathは共通の`$XDG_DATA_HOME/codex-trash/`（既定は`~/.local/share`）へ移す。
//! 退避1件ごとに`<日時>-<番号>/`を作り、`data/`に本体、`manifest.json`に元のpathなどを書く。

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

const USAGE: &str = "usage:\n  codex-trash put [--reason <理由>] <path>...\n  codex-trash list\n  codex-trash restore <id>...\n  codex-trash empty [--yes] [<id>...]\n\n\
put: 削除せずにゴミ箱へ移す。repository内は主checkoutの.codex-trash/、外は共通の場所へ。\n\
list: 退避した物の一覧（id、日時、エージェント、元のpath、理由）。\n\
restore: 元の場所が空いていれば戻す。\n\
empty: 物理削除する。--yesが無ければ対象を表示するだけ。idを省くと全件。";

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
    // 1つでも退避できないpathがあれば、何も動かさない。
    let plans = paths
        .iter()
        .map(|path| plan(global, &home, &cwd, path))
        .collect::<Result<Vec<_>>>()?;
    for plan in plans {
        let entry = put(&plan, &reason, &cwd)?;
        println!("{}\t{}", entry.display(), plan.source.display());
    }
    Ok(())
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

/// `..`や`.`を、symlinkを辿らずに取り除く。
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other),
        }
    }
    result
}

fn plan(global: &Path, home: &Path, cwd: &Path, raw: &str) -> Result<Plan> {
    let source = normalize(&cwd.join(raw));
    fs::symlink_metadata(&source).map_err(|e| format!("{}: 読めません: {e}", source.display()))?;
    let parent = source
        .parent()
        .filter(|_| source.file_name().is_some())
        .ok_or_else(|| format!("{}: rootは退避できません", source.display()))?;
    // 親はsymlinkを解決して比べる（本体はsymlinkならsymlinkのまま動かす）。
    let real_parent =
        fs::canonicalize(parent).map_err(|e| format!("{}: 読めません: {e}", parent.display()))?;
    let real = real_parent.join(source.file_name().unwrap_or_default());
    if home.starts_with(&real) {
        return Err(format!("{}: homeとその上は退避できません", real.display()));
    }
    // worktreeを丸ごと動かすとgitの登録が壊れる。
    if real.join(".git").is_file() {
        return Err(format!(
            "{}: worktreeは`git worktree remove`で片付けてください",
            real.display()
        ));
    }
    let repository = repository_of(&real_parent);
    let (root, exclude) = match &repository {
        Some(repo) => {
            if repo.top.starts_with(&real) || repo.main.starts_with(&real) {
                return Err(format!(
                    "{}: repository全体は退避できません",
                    real.display()
                ));
            }
            if real.starts_with(&repo.common) || real.file_name() == Some(".git".as_ref()) {
                return Err(format!("{}: .gitは退避できません", real.display()));
            }
            (
                repo.main.join(REPO_TRASH),
                Some(repo.common.join("info/exclude")),
            )
        }
        None => (global.to_path_buf(), None),
    };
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

struct Repository {
    /// pathを含むcheckout（worktreeならそのworktree）。
    top: PathBuf,
    /// 共通のgit directory。
    common: PathBuf,
    /// 主checkout。
    main: PathBuf,
}

fn repository_of(directory: &Path) -> Option<Repository> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let text = String::from_utf8(output.stdout).ok()?;
    let mut lines = text.lines();
    let top = fs::canonicalize(lines.next()?).ok()?;
    let common = fs::canonicalize(lines.next()?).ok()?;
    // bareやGIT_DIRが別の場所なら主checkoutが分からないので、共通の場所を使う。
    let main = common
        .parent()
        .filter(|_| common.file_name() == Some(".git".as_ref()))?
        .to_path_buf();
    Some(Repository { top, common, main })
}

fn put(plan: &Plan, reason: &str, cwd: &Path) -> Result<PathBuf> {
    if let Some(exclude) = &plan.exclude {
        ensure_excluded(exclude)?;
        register(&plan.global, &plan.root)?;
    }
    let entry = create_entry(&plan.root)?;
    let name = plan.source.file_name().unwrap_or_default();
    let manifest = json!({
        "version": 1,
        "original": plan.source.to_string_lossy(),
        "trashed_at": agent_guard::timestamp(),
        "agent": agent_guard::session_agent(),
        "reason": reason,
        "cwd": cwd.to_string_lossy(),
    });
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(entry.join(MANIFEST), text + "\n")
        .map_err(|e| format!("{}: 書けません: {e}", entry.display()))?;
    let data = entry.join(DATA);
    fs::create_dir(&data).map_err(|e| format!("{}: 作れません: {e}", data.display()))?;
    if let Err(error) = move_path(&plan.source, &data.join(name)) {
        // 動かせなかった退避は残さない（中身は空なのでここで消してよい）。
        let _ = fs::remove_dir_all(&entry);
        return Err(format!("{}: 移せません: {error}", plan.source.display()));
    }
    Ok(entry)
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

/// renameで移す。別のfile systemなら複製してから元を消す。
fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            if let Err(error) = copy_tree(from, to) {
                let _ = remove(to);
                return Err(error);
            }
            remove(from)
        }
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// symlinkは辿らずにsymlinkとして複製する。
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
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
        for child in fs::read_dir(from)? {
            let child = child?;
            copy_tree(&child.path(), &to.join(child.file_name()))?;
        }
        fs::set_permissions(to, meta.permissions())
    } else if kind.is_file() {
        fs::copy(from, to).map(|_| ())
    } else {
        Err(io::Error::other(format!(
            "{}: 通常のfile・directory・symlink以外は複製できません",
            from.display()
        )))
    }
}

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
            "{}\t{}\t{}\t{}\t{}",
            entry.id(),
            entry.field("trashed_at"),
            entry.field("agent"),
            entry.field("original"),
            entry.field("reason"),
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
        if fs::symlink_metadata(&original).is_ok() {
            return Err(format!("{}: 元の場所が空いていません", original.display()));
        }
        let data = entry
            .data()
            .ok_or_else(|| format!("{}: 中身がありません", entry.id()))?;
        move_path(&data, &original)
            .map_err(|e| format!("{}: 戻せません: {e}", original.display()))?;
        remove(&entry.path).map_err(|e| format!("{}: 片付けられません: {e}", entry.id()))?;
        println!("{}\t{}", entry.id(), original.display());
    }
    Ok(())
}

fn empty_command(global: &Path, args: &[String]) -> Result<()> {
    let yes = args.iter().any(|a| a == "--yes");
    let ids: Vec<String> = args.iter().filter(|a| *a != "--yes").cloned().collect();
    let entries = entries(global);
    let targets: Vec<&Entry> = if ids.is_empty() {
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
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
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

    fn put_all(global: &Path, home: &Path, cwd: &Path, paths: &[&str]) -> Result<Vec<PathBuf>> {
        let plans = paths
            .iter()
            .map(|p| plan(global, home, cwd, p))
            .collect::<Result<Vec<_>>>()?;
        plans.iter().map(|p| put(p, "test", cwd)).collect()
    }

    #[test]
    fn outside_a_repository_goes_to_the_global_trash_and_restores() {
        let dir = TestDirectory::new("global");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let work = dir.0.join("work");
        fs::create_dir_all(work.join("tree/sub")).unwrap();
        fs::write(work.join("tree/sub/a.txt"), "a").unwrap();

        let entry = put_all(&global, &home, &work, &["tree"]).unwrap().remove(0);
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
    fn inside_a_worktree_goes_to_the_main_checkout_and_is_excluded() {
        let dir = TestDirectory::new("repo");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let main = dir.0.join("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(
            &main,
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
        let worktree = dir.0.join("wt");
        git(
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

        let entry = put_all(&global, &home, &worktree, &["junk.txt"])
            .unwrap()
            .remove(0);
        assert!(entry.starts_with(main.join(REPO_TRASH)));
        assert!(!worktree.join("junk.txt").exists());
        let exclude = fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.codex-trash/").count(), 1);
        // 2回目でexcludeを重ねて書かない。
        fs::write(worktree.join("junk2.txt"), "y").unwrap();
        put_all(&global, &home, &worktree, &["junk2.txt"]).unwrap();
        let exclude = fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.codex-trash/").count(), 1);
        // 共通の場所から見つけられる。
        assert_eq!(entries(&global).len(), 2);

        // worktree・.git・ゴミ箱自体は拒否する。
        for refused in [".", "../main/.git", "../main/.codex-trash", ".git"] {
            assert!(
                put_all(&global, &home, &worktree, &[refused]).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn refuses_home_and_missing_paths_without_moving_anything() {
        let dir = TestDirectory::new("refuse");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        fs::create_dir_all(home.join("keep")).unwrap();
        // 1件でも拒否なら、ほかも動かさない。
        assert!(put_all(&global, &home, &home, &["keep", "missing"]).is_err());
        assert!(home.join("keep").exists());
        assert!(put_all(&global, &home, &home, &["."]).is_err());
        assert!(put_all(&global, &home, &home, &[".."]).is_err());
        assert!(put_all(&global, &home, &dir.0, &["global"]).is_err());
    }

    #[test]
    fn empty_needs_yes_and_removes_only_selected_entries() {
        let dir = TestDirectory::new("empty");
        let global = dir.0.join("global");
        let home = dir.0.join("home");
        let work = dir.0.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a"), "a").unwrap();
        fs::write(work.join("b"), "b").unwrap();
        put_all(&global, &home, &work, &["a", "b"]).unwrap();
        let ids: Vec<String> = entries(&global).iter().map(Entry::id).collect();
        assert_eq!(ids.len(), 2);

        empty_command(&global, &[]).unwrap();
        assert_eq!(entries(&global).len(), 2);
        empty_command(&global, &["--yes".into(), ids[0].clone()]).unwrap();
        let left: Vec<String> = entries(&global).iter().map(Entry::id).collect();
        assert_eq!(left, vec![ids[1].clone()]);
        assert!(empty_command(&global, &["--yes".into(), "nope".into()]).is_err());
        empty_command(&global, &["--yes".into()]).unwrap();
        assert!(entries(&global).is_empty());
    }

    #[test]
    fn copy_tree_keeps_symlinks_as_links() {
        let dir = TestDirectory::new("copy");
        let from = dir.0.join("from");
        fs::create_dir_all(from.join("d")).unwrap();
        fs::write(from.join("d/f"), "f").unwrap();
        std::os::unix::fs::symlink("/nonexistent-target", from.join("link")).unwrap();
        let to = dir.0.join("to");
        copy_tree(&from, &to).unwrap();
        assert_eq!(fs::read_to_string(to.join("d/f")).unwrap(), "f");
        assert_eq!(
            fs::read_link(to.join("link")).unwrap(),
            PathBuf::from("/nonexistent-target")
        );
    }
}
