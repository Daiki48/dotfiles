//! 各エージェントの保存ファイルと起動中のプロセスを読み、Sessions欄の行を作る。
//! 読み取りだけを行い、ファイルを書き換えない。Neovim APIには触れない。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use super::model::{self, Activity, Agent, ClaudeSession, Process, RECENT_SECONDS, Row, within};

/// ファイル末尾を読む量。
const TAIL_BYTES: u64 = 64 * 1024;
/// Antigravityの履歴を読む量。
const HISTORY_BYTES: u64 = 256 * 1024;
/// Codexのrolloutを探す日付ディレクトリの数。
const CODEX_DAYS: usize = 3;

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn mtime(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64)
}

fn read_head(path: &Path, limit: u64) -> Option<String> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(limit)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn read_first_line(path: &Path) -> Option<String> {
    let mut line = String::new();
    BufReader::new(File::open(path).ok()?.take(4 * 1024 * 1024))
        .read_line(&mut line)
        .ok()?;
    Some(line)
}

fn read_tail(path: &Path, limit: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(limit))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn list_dir(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .map(|entries| entries.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default()
}

/// リポジトリ本体とworktreeのpath。gitリポジトリでなければcwdだけ。
fn repo_paths(cwd: &Path) -> Vec<PathBuf> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "worktree", "list", "--porcelain"])
        .current_dir(cwd)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.strip_prefix("worktree "))
                .map(PathBuf::from)
                .collect();
            if paths.is_empty() {
                vec![cwd.to_path_buf()]
            } else {
                paths
            }
        }
        _ => vec![cwd.to_path_buf()],
    }
}

/// 起動中のエージェントのプロセス。Linux（WSLを含む）の`/proc`だけで調べる。
#[cfg(target_os = "linux")]
fn processes() -> Vec<Process> {
    let mut found = Vec::new();
    for dir in list_dir(Path::new("/proc")) {
        let Some(pid) = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(agent) = fs::read_to_string(dir.join("comm"))
            .ok()
            .and_then(|c| Agent::from_process(c.trim()))
        else {
            continue;
        };
        let Ok(cwd) = fs::read_link(dir.join("cwd")) else {
            continue;
        };
        // statは`pid (comm) state ppid ...`。commに空白や括弧が入る場合に備え、最後の`)`以降を読む。
        let ppid = fs::read_to_string(dir.join("stat"))
            .ok()
            .and_then(|stat| {
                let rest = &stat[stat.rfind(')')? + 1..];
                rest.split_whitespace().nth(1)?.parse().ok()
            })
            .unwrap_or(0);
        found.push(Process {
            agent,
            pid,
            ppid,
            cwd,
        });
    }
    found
}

#[cfg(not(target_os = "linux"))]
fn processes() -> Vec<Process> {
    Vec::new()
}

fn claude_rows(home: &Path, paths: &[PathBuf], procs: &[Process], now: i64) -> Vec<Row> {
    let base = home.join(".claude");
    let mut rows = Vec::new();
    let mut live_ids = HashSet::new();

    for file in list_dir(&base.join("sessions")) {
        if file.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(session) = fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str::<ClaudeSession>(&t).ok())
        else {
            continue;
        };
        // 記録だけ残ったセッションは、プロセスが無いので除く。
        let Some(process) = procs
            .iter()
            .find(|p| p.agent == Agent::Claude && p.pid == session.pid)
        else {
            continue;
        };
        let cwd = session.cwd.clone().unwrap_or_else(|| process.cwd.clone());
        if !within(&cwd, paths) {
            continue;
        }
        if let Some(id) = &session.session_id {
            live_ids.insert(id.clone());
        }
        rows.push(Row {
            agent: Agent::Claude,
            cwd,
            id: session.session_id,
            name: session.name,
            updated: session.updated_at.map(|ms| ms / 1000).unwrap_or(now),
            activity: model::claude_activity(session.status.as_deref()),
            process: Some(process.clone()),
            estimated: false,
        });
    }

    let prefixes: Vec<String> = paths.iter().map(|p| model::claude_project_dir(p)).collect();
    for dir in list_dir(&base.join("projects")) {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !prefixes.is_empty() && !prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            continue;
        }
        for file in list_dir(&dir) {
            if file.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Some(id) = file.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            let Some(updated) = mtime(&file) else {
                continue;
            };
            if now - updated > RECENT_SECONDS || live_ids.contains(&id) {
                continue;
            }
            let Some(cwd) = read_head(&file, TAIL_BYTES).and_then(|t| model::first_cwd(&t)) else {
                continue;
            };
            if !within(&cwd, paths) {
                continue;
            }
            rows.push(Row {
                agent: Agent::Claude,
                cwd,
                id: Some(id),
                name: None,
                updated,
                activity: Activity::Ended,
                process: None,
                estimated: false,
            });
        }
    }
    rows
}

fn codex_rows(home: &Path, paths: &[PathBuf], procs: &[Process], now: i64) -> Vec<Row> {
    let base = home.join(".codex").join("sessions");
    let mut days: Vec<PathBuf> = list_dir(&base)
        .iter()
        .flat_map(|y| list_dir(y))
        .flat_map(|m| list_dir(&m))
        .filter(|d| d.is_dir())
        .collect();
    days.sort();
    let mut rows = Vec::new();
    for day in days.iter().rev().take(CODEX_DAYS) {
        for file in list_dir(day) {
            if file.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Some(updated) = mtime(&file) else {
                continue;
            };
            if now - updated > RECENT_SECONDS {
                continue;
            }
            let Some(meta) = read_first_line(&file).and_then(|l| model::parse_codex_meta(&l))
            else {
                continue;
            };
            if !within(&meta.cwd, paths) {
                continue;
            }
            let activity = read_tail(&file, TAIL_BYTES)
                .map(|t| model::codex_activity(&t))
                .unwrap_or(Activity::Other("不明".to_string()));
            rows.push(Row {
                agent: Agent::Codex,
                cwd: meta.cwd,
                id: Some(meta.id),
                name: None,
                updated,
                activity,
                process: None,
                estimated: false,
            });
        }
    }
    // プロセスとrolloutを直接結ぶ情報が無いため、同じcwdで最も新しいものを対応付ける（推定）。
    for process in procs.iter().filter(|p| p.agent == Agent::Codex) {
        let candidate = rows
            .iter_mut()
            .filter(|r| r.process.is_none() && r.cwd == process.cwd)
            .max_by_key(|r| r.updated);
        if let Some(row) = candidate {
            row.process = Some(process.clone());
            row.estimated = true;
        }
    }
    rows
}

fn agy_rows(home: &Path, paths: &[PathBuf], procs: &[Process]) -> Vec<Row> {
    let history = home.join(".gemini/antigravity-cli/history.jsonl");
    let Some(text) = read_tail(&history, HISTORY_BYTES) else {
        return Vec::new();
    };
    model::agy_last_inputs(&text)
        .into_iter()
        .filter(|(ws, _)| within(ws, paths))
        .map(|(cwd, updated)| Row {
            agent: Agent::Agy,
            process: procs
                .iter()
                .find(|p| p.agent == Agent::Agy && p.cwd == cwd)
                .cloned(),
            cwd,
            id: None,
            name: None,
            updated,
            activity: Activity::LastInput,
            estimated: false,
        })
        .collect()
}

/// Sessions欄の行を集める。`all`が偽なら、cwdのリポジトリ（worktreeを含む）だけに絞る。
pub fn collect(cwd: &Path, all: bool, now: i64) -> Vec<Row> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let paths = if all { Vec::new() } else { repo_paths(cwd) };
    let all_procs = processes();
    // エージェントが同じ名前の子プロセスを作る場合があるため、親が同じエージェントのものは除く。
    let procs: Vec<Process> = all_procs
        .iter()
        .filter(|p| {
            !all_procs
                .iter()
                .any(|q| q.pid == p.ppid && q.agent == p.agent)
        })
        .filter(|p| within(&p.cwd, &paths))
        .cloned()
        .collect();

    let mut rows = claude_rows(&home, &paths, &procs, now);
    rows.extend(codex_rows(&home, &paths, &procs, now));
    rows.extend(agy_rows(&home, &paths, &procs));

    // 保存ファイルと対応付けられなかった起動中のプロセスも表示する。
    for process in &procs {
        if !rows
            .iter()
            .any(|r| r.process.as_ref().is_some_and(|p| p.pid == process.pid))
        {
            rows.push(Row {
                agent: process.agent,
                cwd: process.cwd.clone(),
                id: None,
                name: None,
                updated: now,
                activity: Activity::Other("起動中".to_string()),
                process: Some(process.clone()),
                estimated: false,
            });
        }
    }
    model::arrange(rows, now)
}
