//! Claude Code・Codex・Antigravity CLIで共有する軽量なGit/GitHub操作ガード。
//!
//! 強制するのは次の3点だけにする。
//! - GitHub操作は`gh`を使う（HTTP clientからのGitHub API直接呼出しを拒否）。
//! - commit・PR・Issue・releaseの本文へAIの署名・生成表記・sessionリンクを含めない。
//! - 共有履歴を壊す操作（保護branchへのpush、lease無しforce push、remote ref削除、
//!   hookの迂回、未確認のrelease作成・release変更・repository設定・secretの変更）を行わない。
//!
//! rebase・merge・コンフリクト解消などのローカル操作とコマンドの連結は許可する。
//! これは運用上の確認であり、任意のプログラムを閉じ込めるsandboxではない。

mod push;
mod secret_files;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::guard::{ai_attribution, contains_secret};

const MAX_INPUT_BYTES: usize = 1024 * 1024;
const MAX_BODY_FILE_BYTES: u64 = 1024 * 1024;
const LOG_LIMIT_BYTES: u64 = 10 * 1024 * 1024;
const PROTECTED_BRANCHES: &[&str] = &["main", "master"];
const GH_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_SHELL_DEPTH: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "antigravity",
        }
    }
}

/// hookから実行を止めるべき理由。
type Denial = String;

/// 1つのコマンド文字列を検査した結果。
#[derive(Debug, Default)]
struct Review {
    denial: Option<Denial>,
    confirmation: Option<&'static str>,
    /// 先行コマンドでpush先・ref・Git設定が変わり得る場合は、別の呼び出しで再評価する。
    push_context_changed: bool,
    /// 拒否した単純コマンド。操作ログには無関係なコマンドの引数を残さない。
    denied: Vec<String>,
    /// 操作ログへ残す書き込み系の単純コマンドと、その操作対象のdirectory。
    writes: Vec<(Vec<String>, Option<PathBuf>)>,
}

/// 設定を変更せず、固定の作業場所だけを指定したGit操作を識別する。
fn plain_git_subcommand(args: &[String]) -> Option<&str> {
    let mut rest = args.get(1..)?;
    while let [flag, path, tail @ ..] = rest {
        if flag != "-C" {
            break;
        }
        if path.contains(['$', '`', '*', '?', '[', '{', '~']) {
            return None;
        }
        rest = tail;
    }
    rest.first().map(String::as_str)
}

/// `git -C <path>`を反映した操作対象のdirectory。
fn git_directory(args: &[String], cwd: Option<&Path>) -> Option<PathBuf> {
    let mut directory = cwd.map(Path::to_path_buf);
    let mut index = 1;
    while let Some(token) = args.get(index) {
        match token.as_str() {
            "-C" => {
                if let Some(path) = args.get(index + 1) {
                    directory = Some(resolve(directory.as_deref(), path));
                }
                index += 2;
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => index += 2,
            other if other.starts_with('-') => index += 1,
            _ => break,
        }
    }
    directory
}

// ---------------------------------------------------------------------------
// shell解析
// ---------------------------------------------------------------------------

/// heredocの区切り語を読み、`<<`の直後から語の終わりまでを消費する。
fn heredoc_delimiter(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    if chars.peek() == Some(&'-') {
        chars.next();
    }
    while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
        chars.next();
    }
    let mut word = String::new();
    while let Some(&c) = chars.peek() {
        match c {
            '\'' | '"' | '\\' => {
                chars.next();
            }
            c if c.is_whitespace() || ";&|()<>".contains(c) => break,
            _ => {
                word.push(c);
                chars.next();
            }
        }
    }
    (!word.is_empty()).then_some(word)
}

/// コマンド文字列を、制御演算子・subshell・command substitutionで区切った
/// 単純コマンド（token列）の並びへ分解する。heredocの本文はコマンドとして解析せず、
/// それを読むコマンドの最後のtokenとして扱う。
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut result = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut heredocs: Vec<(String, usize)> = Vec::new();
    let mut chars = command.chars().peekable();

    fn flush_token(tokens: &mut Vec<String>, current: &mut String, in_token: &mut bool) {
        if *in_token {
            tokens.push(std::mem::take(current));
            *in_token = false;
        }
    }
    fn flush_segment(result: &mut Vec<Vec<String>>, tokens: &mut Vec<String>) {
        if !tokens.is_empty() {
            result.push(std::mem::take(tokens));
        }
    }

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            Some(_) => match c {
                '"' => quote = None,
                '\\' => match chars.peek() {
                    Some(&next) if matches!(next, '"' | '\\' | '$' | '`') => {
                        current.push(next);
                        chars.next();
                    }
                    _ => current.push(c),
                },
                _ => current.push(c),
            },
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next()
                        && next != '\n'
                    {
                        current.push(next);
                        in_token = true;
                    }
                }
                ' ' | '\t' | '\r' => flush_token(&mut tokens, &mut current, &mut in_token),
                '<' if chars.peek() == Some(&'<') => {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        // here-string（<<<）は通常のtokenとして扱う。
                        chars.next();
                        flush_token(&mut tokens, &mut current, &mut in_token);
                        continue;
                    }
                    flush_token(&mut tokens, &mut current, &mut in_token);
                    if let Some(delimiter) = heredoc_delimiter(&mut chars) {
                        // 本文は`<<`を書いたコマンド（次にflushされるsegment）へ渡す。
                        heredocs.push((delimiter, result.len()));
                    }
                }
                '\n' if !heredocs.is_empty() => {
                    flush_token(&mut tokens, &mut current, &mut in_token);
                    flush_segment(&mut result, &mut tokens);
                    for (delimiter, owner) in std::mem::take(&mut heredocs) {
                        let mut body = String::new();
                        loop {
                            let mut line = String::new();
                            let mut ended = true;
                            for next in chars.by_ref() {
                                if next == '\n' {
                                    ended = false;
                                    break;
                                }
                                line.push(next);
                            }
                            if line.trim_start_matches('\t') == delimiter {
                                break;
                            }
                            body.push_str(&line);
                            body.push('\n');
                            if ended {
                                break;
                            }
                        }
                        if let Some(segment) = result.get_mut(owner) {
                            segment.push(body);
                        }
                    }
                }
                ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                    flush_token(&mut tokens, &mut current, &mut in_token);
                    flush_segment(&mut result, &mut tokens);
                }
                // `HEAD@{1}`のようなtoken内の波括弧は区切らず、group commandだけを区切る。
                '{' | '}' if !in_token => flush_segment(&mut result, &mut tokens),
                '$' if chars.peek() == Some(&'(') => {
                    chars.next();
                    flush_token(&mut tokens, &mut current, &mut in_token);
                    flush_segment(&mut result, &mut tokens);
                }
                '#' if !in_token => {
                    for next in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                    flush_segment(&mut result, &mut tokens);
                }
                _ => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }
    flush_token(&mut tokens, &mut current, &mut in_token);
    flush_segment(&mut result, &mut tokens);
    result
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 環境変数代入や`env`・`timeout`などのwrapperを読み飛ばし、実行programの位置を返す。
fn command_start(tokens: &[String]) -> usize {
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if is_assignment(token) {
            index += 1;
            continue;
        }
        match basename(token) {
            "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" => index += 1,
            "sudo" | "doas" => {
                index += 1;
                while let Some(token) = tokens.get(index) {
                    if matches!(
                        token.as_str(),
                        "-u" | "-g" | "-C" | "-h" | "-p" | "-U" | "-r" | "-t" | "-D"
                    ) {
                        index += 2;
                    } else if token.starts_with('-') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                index += 1;
                while let Some(token) = tokens.get(index) {
                    if matches!(token.as_str(), "-u" | "--unset" | "-C" | "--chdir" | "-S") {
                        index += 2;
                    } else if token.starts_with('-') || is_assignment(token) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "command" | "builtin" | "exec" | "nohup" | "time" | "stdbuf" => {
                index += 1;
                while tokens
                    .get(index)
                    .is_some_and(|token| token.starts_with('-'))
                {
                    index += 1;
                }
            }
            "nice" | "ionice" => {
                index += 1;
                while let Some(token) = tokens.get(index) {
                    if matches!(token.as_str(), "-n" | "-c") {
                        index += 2;
                    } else if token.starts_with('-') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            "timeout" => {
                index += 1;
                while let Some(token) = tokens.get(index) {
                    if matches!(token.as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                        index += 2;
                    } else if token.starts_with('-') {
                        index += 1;
                    } else {
                        break;
                    }
                }
                index += 1;
            }
            _ => return index,
        }
    }
    index
}

/// `cd`の移動先を判定できない場合に使う、存在しないdirectory。
/// branchに依存する判定はこのdirectoryで失敗し、安全側（拒否）に倒れる。
const UNKNOWN_DIRECTORY: &str = "/nonexistent/agent-guard-unknown-directory";

fn review_command(command: &str, cwd: Option<&Path>) -> Review {
    let mut review = Review::default();
    review_into(command, cwd.map(Path::to_path_buf), 0, &mut review);
    review
}

fn changed_directory(args: &[String], cwd: Option<&Path>) -> PathBuf {
    let target = args
        .iter()
        .skip(1)
        .find(|token| !token.starts_with('-') || token.as_str() == "-");
    let target = match target {
        None => return home::home_dir().unwrap_or_else(|| PathBuf::from(UNKNOWN_DIRECTORY)),
        Some(target) => target.as_str(),
    };
    if target == "-" || target.contains(['$', '`', '*', '?']) {
        return PathBuf::from(UNKNOWN_DIRECTORY);
    }
    if let Some(rest) = target.strip_prefix("~/")
        && let Some(home) = home::home_dir()
    {
        return home.join(rest);
    }
    resolve(cwd, target)
}

fn review_into(command: &str, cwd: Option<PathBuf>, depth: usize, review: &mut Review) {
    let mut directory = cwd;
    let mut secret_listed = false;
    for tokens in segments(command) {
        if review.denial.is_some() {
            return;
        }
        let start = command_start(&tokens);
        // `value="$(terraform state pull)"`のように、代入側のcommand置換も検査する。
        if let Some(reason) = secret_files::substitution_reason(
            &tokens[..start],
            directory.as_deref(),
            &mut secret_listed,
        ) {
            review.denial = Some(reason);
            review.denied = tokens;
            return;
        }
        let Some(program) = tokens.get(start) else {
            continue;
        };
        let args = &tokens[start..];
        let cwd = directory.as_deref();
        if !matches!(basename(program), "cd" | "pushd")
            && let Some(reason) = secret_files::command_reason(args, cwd, &mut secret_listed)
        {
            review.denial = Some(reason);
            review.denied = tokens;
            return;
        }
        // 署名・秘密情報の検査は、このコマンドのtoken（heredoc本文を含む）だけを対象にする。
        let text = args.join("\n");
        let plain_git = start == 0 && basename(program) == "git";
        let safe_before_push = plain_git
            && matches!(
                plain_git_subcommand(args),
                Some("status" | "diff" | "log" | "show" | "add" | "commit")
            )
            && !args.iter().any(|arg| arg.starts_with("--output"))
            && !text.contains(['$', '`', '>', '<']);
        let result = match basename(program) {
            "cd" | "pushd" => {
                directory = Some(changed_directory(args, cwd));
                Ok(None)
            }
            "git" => git_review(
                args,
                cwd,
                &text,
                plain_git && !review.push_context_changed,
                !review.writes.is_empty(),
                &mut review.confirmation,
            )
            .map(|write| write.then(|| git_directory(args, cwd))),
            "gh" if start > 0
                && args.get(1..3) == Some(&["workflow".to_string(), "run".to_string()][..]) =>
            {
                // 環境変数の前置やenv・sudo経由では、起動の環境（GH_REPOなど）を確かめられない。
                Err(format!(
                    "{WORKFLOW_RUN_DENIAL}（gh workflow runは、環境変数やwrapperを前に付けずに実行してください）"
                ))
            }
            "gh" => gh_review(args, cwd, &text, &mut review.confirmation)
                .map(|write| write.then(|| cwd.map(Path::to_path_buf))),
            "curl" | "wget" | "http" | "https" | "xh" | "aria2c"
                if args.iter().any(|token| github_api_url(token)) =>
            {
                Err(
                    "GitHub APIはHTTP clientで直接呼ばず、ghコマンド（gh api等）を使ってください"
                        .into(),
                )
            }
            "bash" | "sh" | "zsh" | "dash" if depth < MAX_SHELL_DEPTH => {
                if let Some(position) = args.iter().position(|token| {
                    token == "-c"
                        || (token.starts_with('-')
                            && !token.starts_with("--")
                            && token.ends_with('c'))
                }) && let Some(script) = args.get(position + 1)
                {
                    review_into(script, directory.clone(), depth + 1, review);
                }
                Ok(None)
            }
            "eval" if depth < MAX_SHELL_DEPTH => {
                review_into(&args[1..].join(" "), directory.clone(), depth + 1, review);
                Ok(None)
            }
            _ => Ok(None),
        };
        if !safe_before_push && !matches!(basename(program), "cd" | "pushd") {
            review.push_context_changed = true;
        }
        match result {
            Err(reason) => {
                review.denial = Some(reason);
                review.denied = tokens;
            }
            Ok(Some(target)) => review.writes.push((tokens, target)),
            Ok(None) => {}
        }
    }
}

fn github_api_url(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.contains("api.github.com") || lower.contains("uploads.github.com")
}

// ---------------------------------------------------------------------------
// 本文・署名の検査
// ---------------------------------------------------------------------------

/// AIの署名・生成表記・sessionリンクを検出する。
pub(crate) fn attribution_found(text: &str) -> bool {
    if ai_attribution(text) {
        return true;
    }
    let lower = text.to_lowercase();
    const LINKS: &[&str] = &[
        "claude.ai/code",
        "claude.com/claude-code",
        "chatgpt.com/codex",
        "antigravity.google/",
    ];
    if LINKS.iter().any(|link| lower.contains(link)) {
        return true;
    }
    const IDENTITIES: &[&str] = &[
        "claude",
        "codex",
        "openai",
        "chatgpt",
        "gemini",
        "antigravity",
        "copilot",
    ];
    lower
        .match_indices("generated with")
        .any(|(index, phrase)| {
            let tail: String = lower[index + phrase.len()..].chars().take(40).collect();
            IDENTITIES.iter().any(|identity| tail.contains(identity))
        })
}

fn body_reason(text: &str, label: &str) -> Result<(), Denial> {
    if attribution_found(text) {
        return Err(format!(
            "{label}にAIの署名・生成表記・sessionリンクを含めないでください"
        ));
    }
    if contains_secret(text) {
        return Err(format!("{label}に秘密情報らしい値が含まれています"));
    }
    Ok(())
}

fn resolve(cwd: Option<&Path>, path: &str) -> PathBuf {
    let path = Path::new(path);
    match cwd {
        Some(cwd) if path.is_relative() => cwd.join(path),
        _ => path.to_path_buf(),
    }
}

fn file_body_reason(cwd: Option<&Path>, path: &str, label: &str) -> Result<(), Denial> {
    if path == "-" {
        return Ok(());
    }
    let path = resolve(cwd, path);
    let Ok(file) = fs::File::open(&path) else {
        // 存在しないfileはcommand自体が失敗するため、ここでは止めない。
        return Ok(());
    };
    let mut contents = String::new();
    if file
        .take(MAX_BODY_FILE_BYTES)
        .read_to_string(&mut contents)
        .is_err()
    {
        return Ok(());
    }
    body_reason(&contents, label)
}

// ---------------------------------------------------------------------------
// git
// ---------------------------------------------------------------------------

fn run_git(cwd: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    if let Some(cwd) = cwd {
        command.arg("-C").arg(cwd);
    }
    let output = command
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
}

fn current_branch(cwd: Option<&Path>) -> Option<String> {
    run_git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
}

fn default_branch(cwd: Option<&Path>, remote: &str) -> Option<String> {
    let reference = format!("refs/remotes/{remote}/HEAD");
    let value = run_git(cwd, &["symbolic-ref", "--quiet", "--short", &reference])?;
    value
        .strip_prefix(&format!("{remote}/"))
        .map(str::to_string)
}

fn protected_branch(cwd: Option<&Path>, remote: &str, branch: &str) -> bool {
    PROTECTED_BRANCHES.contains(&branch)
        || default_branch(cwd, remote).is_some_and(|default| default == branch)
}

/// `git`の単純コマンドを検査する。書き込み系なら`Ok(true)`を返す。
fn git_review(
    args: &[String],
    cwd: Option<&Path>,
    raw: &str,
    plain: bool,
    after_write: bool,
    confirmation: &mut Option<&'static str>,
) -> Result<bool, Denial> {
    let directory = git_directory(args, cwd);
    let mut index = 1;
    while let Some(token) = args.get(index) {
        match token.as_str() {
            "-C" => index += 2,
            "-c" => {
                if let Some(setting) = args.get(index + 1)
                    && hooks_path_setting(setting)
                {
                    return Err("core.hooksPathを上書きしてGit hookを迂回しないでください".into());
                }
                index += 2;
            }
            "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => index += 2,
            other if other.starts_with("--config-env=") && hooks_path_setting(&other[13..]) => {
                return Err("core.hooksPathを上書きしてGit hookを迂回しないでください".into());
            }
            other if other.starts_with('-') => index += 1,
            _ => break,
        }
    }
    let directory = directory.as_deref();
    let Some(subcommand) = args.get(index) else {
        return Ok(false);
    };
    let rest = &args[index + 1..];
    match subcommand.as_str() {
        "commit" => {
            commit_review(rest, directory, raw)?;
            Ok(true)
        }
        "push" => {
            if !plain || plain_git_subcommand(args) != Some("push") {
                return Err(
                    "送信先や設定が変わる可能性があります。変更後にpushだけを単独で実行してください".into(),
                );
            }
            if push::review(rest, directory, after_write, |endpoint| {
                github_read(endpoint, Duration::from_millis(1800))
            })? {
                request_confirmation(confirmation, "宣言外のtagを新規pushしますか？")?;
            }
            Ok(true)
        }
        "merge" | "rebase" | "cherry-pick" | "revert" | "am" | "pull" => {
            if rest.iter().any(|token| token == "--no-verify") {
                return Err("--no-verifyでGit hookを迂回しないでください".into());
            }
            Ok(true)
        }
        "config" => {
            let reads = [
                "--get",
                "--get-all",
                "--get-regexp",
                "--list",
                "-l",
                "--show-origin",
            ];
            let read_only = rest.iter().any(|token| reads.contains(&token.as_str()))
                || (rest.iter().filter(|token| !token.starts_with('-')).count() <= 1
                    && !rest.iter().any(|token| token.starts_with("--unset")));
            if !read_only && rest.iter().any(|token| hooks_path_setting(token)) {
                return Err("core.hooksPathを変更してGit hookを無効化しないでください".into());
            }
            Ok(!read_only)
        }
        "tag" | "branch" => Ok(rest.iter().any(|token| {
            !token.starts_with('-')
                || matches!(
                    token.as_str(),
                    "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy"
                )
        })),
        "worktree" => Ok(rest.first().is_some_and(|action| {
            matches!(
                action.as_str(),
                "add" | "remove" | "move" | "prune" | "repair" | "lock" | "unlock"
            )
        })),
        "stash" => Ok(!rest
            .first()
            .is_some_and(|action| matches!(action.as_str(), "list" | "show"))),
        "reset" | "restore" | "checkout" | "switch" | "apply" | "clean" | "rm" | "mv" | "init"
        | "clone" | "submodule" | "notes" | "update-ref" | "commit-tree" => Ok(true),
        _ => Ok(false),
    }
}

fn hooks_path_setting(value: &str) -> bool {
    value.to_ascii_lowercase().starts_with("core.hookspath")
}

fn commit_review(rest: &[String], cwd: Option<&Path>, raw: &str) -> Result<(), Denial> {
    let mut index = 0;
    while let Some(token) = rest.get(index) {
        index += 1;
        if token == "--" {
            break;
        }
        if token == "--no-verify" {
            return Err("--no-verifyでGit hookを迂回しないでください".into());
        }
        if let Some(path) = token.strip_prefix("--file=") {
            file_body_reason(cwd, path, "commit message")?;
            continue;
        }
        if token == "--file" {
            if let Some(path) = rest.get(index) {
                file_body_reason(cwd, path, "commit message")?;
            }
            index += 1;
            continue;
        }
        if matches!(
            token.as_str(),
            "--message"
                | "--author"
                | "--date"
                | "--reuse-message"
                | "--reedit-message"
                | "--fixup"
                | "--squash"
                | "--template"
                | "--cleanup"
                | "--trailer"
        ) {
            index += 1;
            continue;
        }
        if token.starts_with('-') && !token.starts_with("--") {
            let flags: Vec<char> = token.chars().skip(1).collect();
            for (position, flag) in flags.iter().enumerate() {
                if *flag == 'n' {
                    return Err("--no-verify（-n）でGit hookを迂回しないでください".into());
                }
                if *flag == 'u' {
                    // `-uno`のように値を直結する。
                    break;
                }
                if matches!(flag, 'm' | 'F' | 'C' | 'c' | 't') {
                    let attached: String = flags[position + 1..].iter().collect();
                    let value = if attached.is_empty() {
                        index += 1;
                        rest.get(index - 1).cloned()
                    } else {
                        Some(attached)
                    };
                    if *flag == 'F'
                        && let Some(path) = value
                    {
                        file_body_reason(cwd, &path, "commit message")?;
                    }
                    break;
                }
            }
        }
    }
    body_reason(raw, "commit message")
}

fn request_confirmation(
    slot: &mut Option<&'static str>,
    reason: &'static str,
) -> Result<(), Denial> {
    if slot.replace(reason).is_some() {
        return Err("確認が必要な操作は1件ずつ実行してください".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// gh
// ---------------------------------------------------------------------------

fn gh_positionals(args: &[String]) -> Vec<&str> {
    const VALUE_FLAGS: &[&str] = &[
        "-R",
        "--repo",
        "-X",
        "--method",
        "-H",
        "--header",
        "-f",
        "--field",
        "-F",
        "--raw-field",
        "--body",
        "-b",
        "--body-file",
        "--title",
        "-t",
        "--subject",
        "--input",
        "--jq",
        "-q",
        "--template",
        "--json",
        "--hostname",
        "--base",
        "-B",
        "--head",
        "-H",
        "--label",
        "-l",
        "--assignee",
        "-a",
        "--reviewer",
        "-r",
        "--milestone",
        "-m",
        "--match-head-commit",
        "--author-email",
    ];
    let mut values = Vec::new();
    let mut index = 1;
    while let Some(token) = args.get(index) {
        index += 1;
        if VALUE_FLAGS.contains(&token.as_str()) {
            index += 1;
        } else if !token.starts_with('-') {
            values.push(token.as_str());
        }
    }
    values
}

fn flag_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    for (index, token) in args.iter().enumerate() {
        for name in names {
            if token == name {
                return args.get(index + 1).map(String::as_str);
            }
            if let Some(value) = token
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
            {
                return Some(value);
            }
        }
    }
    None
}

/// `gh`の単純コマンドを検査する。書き込み系なら`Ok(true)`を返す。
fn gh_review(
    args: &[String],
    cwd: Option<&Path>,
    raw: &str,
    confirmation: &mut Option<&'static str>,
) -> Result<bool, Denial> {
    let positionals = gh_positionals(args);
    let group = positionals.first().copied().unwrap_or_default();
    let action = positionals.get(1).copied().unwrap_or_default();
    match (group, action) {
        ("auth", "token") => {
            return Err("認証tokenを表示・取得しないでください".into());
        }
        ("repo", "delete" | "archive" | "unarchive" | "rename" | "edit") => {
            return Err("repositoryの削除・設定変更はDaikiの確認が必要です".into());
        }
        ("release", "create") => {
            request_confirmation(confirmation, "Releaseを作成しますか？")?;
            if let Some(path) = flag_value(args, &["--notes-file"]) {
                file_body_reason(cwd, path, "Releaseの本文")?;
            }
        }
        ("release", "delete" | "edit" | "upload" | "delete-asset") => {
            return Err("releaseの操作はDaikiの明示依頼がある場合だけ行ってください".into());
        }
        ("secret" | "variable", "set" | "delete" | "remove") => {
            return Err("secret・variableの変更はDaikiの確認が必要です".into());
        }
        ("ssh-key" | "gpg-key", "add" | "delete") => {
            return Err("鍵の登録・削除はDaikiの確認が必要です".into());
        }
        ("workflow", "run") => {
            dispatchable_workflow_reason(args, fetch_dispatchable_workflows)?;
            return Ok(true);
        }
        ("workflow", "enable" | "disable") => return Err(WORKFLOW_RUN_DENIAL.into()),
        ("pr", "merge") => {
            if args.iter().any(|token| token == "--admin") {
                return Err("--adminで保護を迂回してmergeしないでください".into());
            }
            body_reason(raw, "merge commit")?;
            merge_checks_reason(args, cwd)?;
            dispatchable_declaration_merge_reason(args, cwd)?;
            return Ok(true);
        }
        ("api", _) => return api_review(args, cwd, raw),
        _ => {}
    }

    let read_actions = [
        "view", "list", "status", "checks", "diff", "watch", "download", "browse", "",
    ];
    let read_groups = [
        "search",
        "help",
        "version",
        "completion",
        "auth",
        "config",
        "alias",
        "extension",
        "codespace",
        "status",
    ];
    let write = !read_groups.contains(&group) && !read_actions.contains(&action);
    if write {
        let body_label = format!("gh {group} {action}の本文");
        body_reason(raw, &body_label)?;
        if let Some(path) = flag_value(args, &["--body-file"]) {
            file_body_reason(cwd, path, &body_label)?;
        }
        if matches!(group, "pr" | "issue" | "release")
            && let Some(path) = flag_value(args, &["-F"])
        {
            file_body_reason(cwd, path, &body_label)?;
        }
    }
    Ok(write)
}

/// `-X POST`・`-XPOST`・`--method POST`・`--method=POST`からHTTP methodを読む。
fn api_method(args: &[String]) -> String {
    let attached = args.iter().find_map(|token| {
        token
            .strip_prefix("-X")
            .map(|method| method.trim_start_matches('='))
            .filter(|method| !method.is_empty())
    });
    attached
        .or_else(|| flag_value(args, &["-X", "--method"]))
        .map(str::to_ascii_uppercase)
        .unwrap_or_default()
}

/// repository設定・workflow起動・checkを経ないmergeに当たるREST endpoint。
fn guarded_endpoint(endpoint: &str) -> Option<&'static str> {
    let endpoint = endpoint.to_ascii_lowercase();
    let path = endpoint
        .trim_start_matches('/')
        .split('?')
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    let parts: Vec<&str> = path.split('/').collect();
    const SETTINGS: &[&str] = &[
        "rulesets",
        "protection",
        "collaborators",
        "hooks",
        "keys",
        "secrets",
        "variables",
        "environments",
        "releases",
    ];
    if parts
        .windows(2)
        .any(|pair| matches!(pair, ["git", "refs" | "ref" | "tags"]))
    {
        return Some("gh apiでref・tagを変更しないでください");
    }
    if parts.iter().any(|part| SETTINGS.contains(part)) {
        return Some("gh apiでのrepository設定・secret・releaseの変更はDaikiの確認が必要です");
    }
    if parts.first() == Some(&"repos") && parts.len() == 3 {
        return Some("gh apiでのrepository設定の変更はDaikiの確認が必要です");
    }
    if parts.last() == Some(&"dispatches")
        || (parts.contains(&"workflows") && matches!(parts.last(), Some(&"enable" | &"disable")))
    {
        return Some(WORKFLOW_RUN_DENIAL);
    }
    if parts.contains(&"pulls") && parts.last() == Some(&"merge") {
        return Some("PRのmergeはcheckを確認するgh pr mergeで行ってください");
    }
    None
}

fn api_review(args: &[String], cwd: Option<&Path>, raw: &str) -> Result<bool, Denial> {
    let method = api_method(args);
    let has_fields = args.iter().any(|token| {
        matches!(
            token.as_str(),
            "-f" | "-F" | "--field" | "--raw-field" | "--input"
        ) || token.starts_with("--field=")
            || token.starts_with("--raw-field=")
            || token.starts_with("--input=")
            || token.starts_with("-f")
            || token.starts_with("-F")
    });
    let write = !(method.is_empty() || method == "GET") || has_fields;
    if method == "DELETE" {
        return Err("gh apiでのDELETEはDaikiの確認が必要です".into());
    }
    if !write {
        return Ok(false);
    }
    let endpoint = gh_positionals(args).get(1).copied().unwrap_or_default();
    if let Some(reason) = guarded_endpoint(endpoint) {
        return Err(reason.into());
    }
    if endpoint.trim_matches('/') == "graphql" {
        if args
            .iter()
            .any(|arg| arg == "--input" || arg.starts_with("--input=") || arg.contains("query=@"))
        {
            return Err("外部入力のGraphQL操作はref・releaseの変更を判定できません".into());
        }
        let lower = raw.to_ascii_lowercase();
        if [
            "deleterepository",
            "updaterepository",
            "archiverepository",
            "deleteref",
            "createref",
            "updateref",
            "createrelease",
            "updaterelease",
            "deleterelease",
        ]
        .iter()
        .any(|mutation| lower.contains(mutation))
        {
            return Err("GraphQLでのrepository・refの削除や設定変更はDaikiの確認が必要です".into());
        }
    }
    body_reason(raw, "gh apiの送信内容")?;
    for (index, token) in args.iter().enumerate() {
        let value = if matches!(token.as_str(), "-F" | "--field") {
            args.get(index + 1).map(String::as_str)
        } else {
            token.strip_prefix("--field=")
        };
        if let Some(path) = value
            .and_then(|value| value.split_once("=@"))
            .map(|(_, path)| path)
        {
            file_body_reason(cwd, path, "gh apiの送信内容")?;
        }
    }
    if let Some(path) = flag_value(args, &["--input"]) {
        file_body_reason(cwd, path, "gh apiの送信内容")?;
    }
    Ok(true)
}

/// agentが起動してよいworkflowを、repository自身が宣言するfile。remoteの`main`から読む。
const DISPATCHABLE_WORKFLOWS: &str = ".github/agent-dispatchable-workflows";
const WORKFLOW_RUN_DENIAL: &str =
    "workflowの手動起動・有効化の切替はDaikiの明示依頼がある場合だけ行ってください";

/// `gh workflow run`の許可を判断するために必要な形。
#[derive(Debug, PartialEq, Eq)]
struct WorkflowRun<'a> {
    repository: &'a str,
    name: &'a str,
}

fn plain_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `gh workflow run <file> --ref main --repo <owner>/<repo>`の形なら、対象を返す。
/// 起動先は環境変数・`gh repo set-default`・cwdに左右されないよう`--repo`で必ず明示させ、
/// 宣言も同じ値のrepositoryから読む。入力値と`main`以外のrefは受け付けない。
fn dispatchable_workflow_shape(args: &[String]) -> Option<WorkflowRun<'_>> {
    let rest = match args {
        [gh, workflow, run, rest @ ..]
            if basename(gh) == "gh" && workflow == "workflow" && run == "run" =>
        {
            rest
        }
        _ => return None,
    };
    let mut name = None;
    let mut repository = None;
    let mut main_ref = false;
    let mut index = 0;
    while let Some(token) = rest.get(index) {
        index += 1;
        let (flag, inline) = match token.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (token.as_str(), None),
        };
        let mut value = || match inline {
            Some(value) => Some(value),
            None => {
                index += 1;
                rest.get(index - 1).map(String::as_str)
            }
        };
        match flag {
            "--ref" | "-r" if !main_ref => {
                if value()? != "main" {
                    return None;
                }
                main_ref = true;
            }
            "--repo" | "-R" if repository.is_none() => repository = Some(value()?),
            name_token if inline.is_none() && !name_token.starts_with('-') && name.is_none() => {
                name = Some(name_token)
            }
            _ => return None,
        }
    }
    let name = name?;
    let stem = name
        .strip_suffix(".yml")
        .or_else(|| name.strip_suffix(".yaml"))?;
    let repository = repository?;
    let (owner, repo) = repository.split_once('/')?;
    (main_ref && plain_name(stem) && plain_name(owner) && plain_name(repo))
        .then_some(WorkflowRun { repository, name })
}

/// 宣言fileに、空行と`#`のcommentを除いて同じfile名の行があるか。
fn dispatchable_workflow_declared(contents: &str, name: &str) -> bool {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|line| line == name)
}

/// remoteの`main`にある宣言fileを読む。取得できない場合はNone。
fn fetch_dispatchable_workflows(repository: &str) -> Option<String> {
    github_read(
        &format!("repos/{repository}/contents/{DISPATCHABLE_WORKFLOWS}?ref=main"),
        GH_CHECK_TIMEOUT,
    )
}

fn github_read(endpoint: &str, timeout: Duration) -> Option<String> {
    let mut command = Command::new("gh");
    command.args([
        "api",
        "--hostname",
        "github.com",
        "--header",
        "Accept: application/vnd.github.raw+json",
        endpoint,
    ]);
    let (contents, _, success) = run_with_timeout(command, timeout)?;
    success.then_some(contents)
}

/// repositoryが宣言したworkflowを`main`で起動する場合だけ許可する。
/// 宣言は作業treeではなくremoteの`main`から読む。宣言fileを変えるPRはagentがmergeできない。
fn dispatchable_workflow_reason(
    args: &[String],
    fetch: impl FnOnce(&str) -> Option<String>,
) -> Result<(), Denial> {
    let Some(run) = dispatchable_workflow_shape(args) else {
        return Err(format!(
            "{WORKFLOW_RUN_DENIAL}（agentが起動できるのは、宣言済みのworkflowを`gh workflow run <file名> --ref main --repo <owner>/<repo>`の形で起動する場合だけです）"
        ));
    };
    match fetch(run.repository) {
        None => Err(format!(
            "{WORKFLOW_RUN_DENIAL}（{}の宣言を取得できませんでした）",
            run.repository
        )),
        Some(contents) if dispatchable_workflow_declared(&contents, run.name) => Ok(()),
        Some(_) => Err(format!(
            "{WORKFLOW_RUN_DENIAL}（{}は{DISPATCHABLE_WORKFLOWS}で宣言されていません）",
            run.name
        )),
    }
}

/// 宣言fileを変えるPRは人がmergeする。agentが自分で起動の許可を広げられないようにする。
fn dispatchable_declaration_merge_reason(
    args: &[String],
    cwd: Option<&Path>,
) -> Result<(), Denial> {
    let positionals = gh_positionals(args);
    let mut command = Command::new("gh");
    command.args(["pr", "view"]);
    if let Some(selector) = positionals.get(2) {
        command.arg(selector);
    }
    if let Some(repository) = flag_value(args, &["-R", "--repo"]) {
        command.args(["--repo", repository]);
    }
    command.args(["--json", "files,changedFiles", "--jq", "if (.files | length) == .changedFiles then .files[].path else error(\"incomplete file list\") end"]);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let Some((stdout, _, true)) = run_with_timeout(command, GH_CHECK_TIMEOUT) else {
        return Err(
            "PRの変更fileを確認できません。gh pr viewで確認してからmergeしてください".into(),
        );
    };
    if stdout.trim().is_empty()
        || stdout
            .lines()
            .any(|path| matches!(path.trim(), DISPATCHABLE_WORKFLOWS | push::DECLARATION))
    {
        return Err("workflow・tagの許可宣言を変えるPRはDaikiがmergeしてください".into());
    }
    Ok(())
}

/// mergeは、PRのcheckがすべて成功（またはcheck無し）の場合だけ許可する。
fn merge_checks_reason(args: &[String], cwd: Option<&Path>) -> Result<(), Denial> {
    let positionals = gh_positionals(args);
    let mut command = Command::new("gh");
    command.args(["pr", "checks"]);
    if let Some(selector) = positionals.get(2) {
        command.arg(selector);
    }
    if let Some(repository) = flag_value(args, &["-R", "--repo"]) {
        command.args(["--repo", repository]);
    }
    command.args(["--json", "bucket,name"]);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let Some((stdout, stderr, _)) = run_with_timeout(command, GH_CHECK_TIMEOUT) else {
        return Err(
            "PRのCI状態を確認できません。gh pr checksで状態を確認してからmergeしてください".into(),
        );
    };
    let checks: Vec<Value> = match serde_json::from_str(&stdout) {
        Ok(checks) => checks,
        Err(_) if stderr.contains("no checks reported") => return Ok(()),
        Err(_) => {
            return Err(
                "PRのCI状態を確認できません。gh pr checksで状態を確認してからmergeしてください"
                    .into(),
            );
        }
    };
    let bucket = |name: &str| {
        checks
            .iter()
            .filter(|check| check["bucket"] == name)
            .filter_map(|check| check["name"].as_str())
            .collect::<Vec<_>>()
    };
    let failed = [bucket("fail"), bucket("cancel")].concat();
    if !failed.is_empty() {
        return Err(format!(
            "失敗したcheckがあるためmergeできません: {}",
            failed.join(", ")
        ));
    }
    let pending = bucket("pending");
    if !pending.is_empty() {
        return Err(format!(
            "checkが完了していません。完了を待ってからmergeしてください: {}",
            pending.join(", ")
        ));
    }
    Ok(())
}

/// 出力をpipe容量で詰まらせないよう別threadで読み、期限を過ぎたら停止する。
fn run_with_timeout(mut command: Command, timeout: Duration) -> Option<(String, String, bool)> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let pid = child.id();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(output)) => Some((
            String::from_utf8(output.stdout).ok()?,
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.success(),
        )),
        Ok(Err(_)) => None,
        Err(_) => {
            #[cfg(unix)]
            if let Ok(pid) = i32::try_from(pid) {
                // SAFETY: 自分が起動し、まだ回収していない子processへのsignal送信。
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 操作ログ
// ---------------------------------------------------------------------------

fn log_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home::home_dir().map(|home| home.join(".local/state")))?;
    Some(state.join("agent-ops/operations.log"))
}

/// URLに埋め込まれた認証情報（`scheme://user:pass@host`）を伏せる。
fn redact_url_credentials(token: &str) -> String {
    let mut result = String::new();
    let mut rest = token;
    while let Some(index) = rest.find("://") {
        let (head, tail) = rest.split_at(index + 3);
        result.push_str(head);
        let authority_end = tail.find(['/', ' ', '?', '#']).unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                result.push_str("<redacted>");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    result.push_str(rest);
    result
}

/// 本文・ヘッダ・設定値・環境変数・秘密情報らしい値を伏せ、1行へ収める。
fn redact(tokens: &[String]) -> String {
    let start = command_start(tokens);
    let program = tokens.get(start).map_or("", |token| basename(token));
    let hidden: &[&str] = match program {
        "git" => &["-m", "--message", "-F", "--file", "--trailer", "-c"],
        "gh" => &[
            "-b",
            "--body",
            "--body-file",
            "-t",
            "--title",
            "--subject",
            "-f",
            "--field",
            "-F",
            "--raw-field",
            "--input",
            "-H",
            "--header",
        ],
        _ => &[
            "-H",
            "--header",
            "-u",
            "--user",
            "-d",
            "--data",
            "--data-raw",
            "--data-binary",
            "-F",
            "--form",
        ],
    };
    let mut parts = Vec::new();
    let mut hide_next = false;
    for token in tokens {
        if hide_next || token.contains('\n') {
            parts.push("<redacted>".to_string());
            hide_next = false;
            continue;
        }
        let token = &redact_url_credentials(token);
        if is_assignment(token) {
            let name = token.split_once('=').map_or("", |(name, _)| name);
            parts.push(format!("{name}=<redacted>"));
            continue;
        }
        if let Some((flag, _)) = token.split_once('=')
            && hidden.contains(&flag)
        {
            parts.push(format!("{flag}=<redacted>"));
            continue;
        }
        if hidden.contains(&token.as_str()) {
            parts.push(token.clone());
            hide_next = true;
            continue;
        }
        if program == "git"
            && token.starts_with('-')
            && !token.starts_with("--")
            && token.len() > 2
            && let Some(position) = token.find(['m', 'F'])
        {
            parts.push(format!("{}<redacted>", &token[..=position]));
            hide_next = position == token.len() - 1;
            continue;
        }
        if contains_secret(token) {
            parts.push("<redacted>".to_string());
            continue;
        }
        let shortened: String = token.chars().take(120).collect();
        parts.push(shortened);
    }
    parts
        .join(" ")
        .replace(['\n', '\r', '\t'], " ")
        .chars()
        .take(400)
        .collect()
}

pub(crate) fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs()) as i64;
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    // Howard Hinnantのcivil_from_daysでUTCの日付へ変換する。
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

fn repository_label(cwd: Option<&Path>) -> (String, String) {
    let repository = run_git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map(PathBuf::from)
    .and_then(|common| {
        let common = if common.file_name().is_some_and(|name| name == ".git") {
            common.parent().map(Path::to_path_buf)
        } else {
            Some(common)
        }?;
        common
            .file_name()
            .map(|name| name.to_string_lossy().trim_end_matches(".git").to_string())
    })
    .unwrap_or_else(|| "-".to_string());
    let branch = current_branch(cwd).unwrap_or_else(|| "-".to_string());
    (repository, branch)
}

/// 失敗しても操作は止めない。ログは非公開の0600 fileへ上限付きで追記する。
fn append_log(agent: &str, decision: &str, cwd: Option<&Path>, command: &str, reason: &str) {
    let Some(path) = log_path() else {
        return;
    };
    let (repository, branch) = repository_label(cwd);
    let line = format!(
        "{}\t{agent}\t{decision}\t{repository}\t{branch}\t{command}\t{}\n",
        timestamp(),
        reason.replace(['\n', '\t'], " ")
    );
    let _ = write_log_line(&path, &line);
}

fn write_log_line(path: &Path, line: &str) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::NotFound)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(directory)?;
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() > LOG_LIMIT_BYTES) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        let permissions = file.metadata()?.permissions();
        if permissions.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    file.write_all(line.as_bytes())
}

// ---------------------------------------------------------------------------
// hook入口
// ---------------------------------------------------------------------------

fn hook_command(agent: Agent, input: &Value) -> Option<(String, Option<PathBuf>)> {
    let (command, cwd) = match agent {
        Agent::Antigravity => (
            input.pointer("/toolCall/args/CommandLine").cloned(),
            input["cwd"].as_str(),
        ),
        Agent::Claude | Agent::Codex => (
            input
                .pointer("/tool_input/command")
                .or_else(|| input.pointer("/tool_input/cmd"))
                .cloned(),
            input["cwd"].as_str(),
        ),
    };
    let command = match command? {
        Value::String(command) => command,
        Value::Array(parts) => parts
            .iter()
            .filter_map(Value::as_str)
            .map(|part| {
                if part
                    .chars()
                    .any(|c| c.is_whitespace() || "'\"$`\\".contains(c))
                {
                    format!("'{}'", part.replace('\'', r"'\''"))
                } else {
                    part.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let cwd = cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from);
    Some((command, cwd))
}

/// Claude Codeのfile操作tool（Read・Edit・Write・NotebookEdit・Grep）が対象とするpathとglob。
fn file_tool_path(agent: Agent, input: &Value) -> Option<(Vec<String>, Option<PathBuf>)> {
    if agent != Agent::Claude {
        return None;
    }
    let pointers: &[&str] = match input["tool_name"].as_str()? {
        "Read" | "Edit" | "MultiEdit" | "Write" => &["/tool_input/file_path"],
        "NotebookEdit" => &["/tool_input/notebook_path"],
        "Grep" => &["/tool_input/path", "/tool_input/glob"],
        _ => return None,
    };
    let paths = pointers
        .iter()
        .filter_map(|pointer| input.pointer(pointer)?.as_str())
        .map(String::from)
        .collect();
    let cwd = input["cwd"]
        .as_str()
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from);
    Some((paths, cwd))
}

fn confirmation_output(agent: Agent, reason: &str) -> Option<Value> {
    match agent {
        Agent::Claude => Some(json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse", "permissionDecision": "ask", "permissionDecisionReason": reason
        }})),
        Agent::Antigravity => Some(json!({"decision": "force_ask", "reason": reason})),
        Agent::Codex => None,
    }
}

fn emit_allow(agent: Agent) -> i32 {
    if agent == Agent::Antigravity {
        println!("{}", json!({"decision": "allow"}));
    }
    0
}

fn emit_deny(agent: Agent, reason: &str) -> i32 {
    let message = format!("[agent-guard] {reason}");
    match agent {
        Agent::Antigravity => {
            println!("{}", json!({"decision": "deny", "reason": message}));
            0
        }
        Agent::Claude | Agent::Codex => {
            println!(
                "{}",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": message,
                }})
            );
            eprintln!("{message}");
            2
        }
    }
}

/// エージェントのPreToolUse hook。panicしても許可へ倒れないよう拒否として返す。
pub(crate) fn hook_entrypoint(agent: Agent) -> i32 {
    std::panic::set_hook(Box::new(|_| {}));
    std::panic::catch_unwind(|| review_hook_input(agent))
        .unwrap_or_else(|_| emit_deny(agent, "hookの内部エラーで操作を検査できません"))
}

fn review_hook_input(agent: Agent) -> i32 {
    let mut input = Vec::new();
    let read = io::stdin()
        .lock()
        .take(MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut input);
    if read.is_err() || input.len() > MAX_INPUT_BYTES {
        return emit_deny(agent, "hook入力を読み取れません");
    }
    let Ok(input) = serde_json::from_slice::<Value>(&input) else {
        return emit_deny(agent, "hook入力のJSONを解析できません");
    };
    if let Some((paths, cwd)) = file_tool_path(agent, &input) {
        for path in &paths {
            if let Some(reason) = secret_files::path_reason(path, cwd.as_deref()) {
                append_log(agent.name(), "deny", cwd.as_deref(), path, &reason);
                return emit_deny(agent, &reason);
            }
        }
        return emit_allow(agent);
    }
    let Some((command, cwd)) = hook_command(agent, &input) else {
        // shell以外のtoolや形式外の入力は対象外。
        return emit_allow(agent);
    };
    let review = review_command(&command, cwd.as_deref());
    if let Some(reason) = review.denial {
        append_log(
            agent.name(),
            "deny",
            cwd.as_deref(),
            &redact(&review.denied),
            &reason,
        );
        return emit_deny(agent, &reason);
    }
    if let Some(reason) = review.confirmation {
        let output = confirmation_output(agent, reason);
        for (tokens, directory) in &review.writes {
            append_log(
                agent.name(),
                if output.is_some() { "ask" } else { "deny" },
                directory.as_deref(),
                &redact(tokens),
                reason,
            );
        }
        let Some(output) = output else {
            return emit_deny(
                agent,
                "操作ごとの確認に対応していないためDaikiが実行してください",
            );
        };
        println!("{output}");
        return 0;
    }
    for (tokens, directory) in &review.writes {
        append_log(
            agent.name(),
            "allow",
            directory.as_deref(),
            &redact(tokens),
            "",
        );
    }
    emit_allow(agent)
}

// ---------------------------------------------------------------------------
// Git hook（core.hooksPathから全ツール共通で実行）
// ---------------------------------------------------------------------------

pub(crate) fn session_agent() -> &'static str {
    if std::env::var_os("CLAUDECODE").is_some() {
        "claude"
    } else if std::env::var_os("CODEX_THREAD_ID").is_some() {
        "codex"
    } else {
        "git"
    }
}

fn commit_message_reason(message: &str) -> Result<(), Denial> {
    let mut body = String::new();
    for line in message.lines() {
        if line.starts_with("# ------------------------ >8") {
            break;
        }
        if !line.starts_with('#') {
            body.push_str(line);
            body.push('\n');
        }
    }
    body_reason(&body, "commit message")
}

fn pre_push_reason(remote: &str, updates: &str) -> Result<(), Denial> {
    for line in updates.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, local_sha, remote_ref, _] = fields.as_slice() else {
            continue;
        };
        let Some(branch) = remote_ref.strip_prefix("refs/heads/") else {
            continue;
        };
        if !protected_branch(None, remote, branch) {
            continue;
        }
        if local_sha.chars().all(|c| c == '0') {
            return Err(format!("保護branch（{branch}）を削除しないでください"));
        }
        return Err(format!(
            "保護branch（{branch}）へ直接pushせず、作業branchからPRを経由してください"
        ));
    }
    Ok(())
}

fn repository_hook(name: &str) -> Option<PathBuf> {
    let common = run_git(
        None,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let hook = Path::new(&common).join("hooks").join(name);
    #[cfg(unix)]
    let executable =
        fs::metadata(&hook).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    #[cfg(not(unix))]
    let executable = hook.is_file();
    executable.then_some(hook)
}

fn chain_repository_hook(name: &str, args: &[OsString], stdin: Option<&[u8]>) -> i32 {
    let Some(hook) = repository_hook(name) else {
        return 0;
    };
    let mut command = Command::new(hook);
    command.args(args);
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let Ok(mut child) = command.spawn() else {
        eprintln!("[agent-guard] repository固有の{name} hookを実行できません");
        return 1;
    };
    if let Some(data) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        let _ = pipe.write_all(data);
    }
    child
        .wait()
        .ok()
        .and_then(|status| status.code())
        .unwrap_or(1)
}

/// `core.hooksPath`へ置いたGit hookの入口。repository固有のhookへも引き継ぐ。
pub(crate) fn git_hook_entrypoint(args: Vec<OsString>) -> i32 {
    let Some(name) = args.first().and_then(|name| name.to_str()) else {
        return 2;
    };
    let rest = &args[1..];
    let mut stdin_data = None;
    let result = match name {
        "commit-msg" => {
            let message = rest
                .first()
                .and_then(|path| fs::read_to_string(path).ok())
                .unwrap_or_default();
            commit_message_reason(&message)
        }
        "pre-push" => {
            let mut updates = Vec::new();
            let _ = io::stdin()
                .lock()
                .take(MAX_INPUT_BYTES as u64)
                .read_to_end(&mut updates);
            let remote = rest
                .first()
                .and_then(|remote| remote.to_str())
                .unwrap_or("origin")
                .to_string();
            let result = pre_push_reason(&remote, &String::from_utf8_lossy(&updates));
            stdin_data = Some(updates);
            result
        }
        _ => Ok(()),
    };
    if let Err(reason) = result {
        eprintln!("[agent-guard] {reason}");
        append_log(
            session_agent(),
            "deny",
            None,
            &format!("git {name}"),
            &reason,
        );
        return 1;
    }
    chain_repository_hook(name, rest, stdin_data.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deny(command: &str) -> Option<String> {
        review_command(command, None).denial
    }

    #[test]
    fn segments_split_operators_but_keep_quoted_text() {
        assert_eq!(
            segments("git status && git log --oneline | head -n 3; echo 'a && b'"),
            vec![
                vec!["git".to_string(), "status".into()],
                vec!["git".into(), "log".into(), "--oneline".into()],
                vec!["head".into(), "-n".into(), "3".into()],
                vec!["echo".into(), "a && b".into()],
            ]
        );
        assert_eq!(
            command_start(&[
                "FOO=1".into(),
                "env".into(),
                "-u".into(),
                "X".into(),
                "git".into()
            ]),
            4
        );
        assert_eq!(
            segments("git reset --hard HEAD@{1} && { git status; }"),
            vec![
                vec![
                    "git".to_string(),
                    "reset".into(),
                    "--hard".into(),
                    "HEAD@{1}".into()
                ],
                vec!["git".into(), "status".into()],
            ]
        );
    }

    #[test]
    fn local_history_operations_and_chains_are_allowed() {
        for command in [
            "git rebase origin/main",
            "git rebase --continue",
            "git merge --no-ff feature/example",
            "git cherry-pick abc123",
            "git stash && git switch -c fix/example && git stash pop",
            "git status; git diff --stat | head -n 5",
            "git reset --hard HEAD~1",
            "gh pr list && gh issue view 1",
            "curl -fsSL https://example.com/install.sh -o install.sh",
        ] {
            assert_eq!(deny(command), None, "{command}");
        }
    }

    #[test]
    fn shared_history_destruction_is_denied() {
        for command in [
            "git push --force origin fix/example",
            "git push -f origin fix/example",
            "git push origin +fix/example",
            "git push origin --delete fix/example",
            "git push origin :fix/example",
            "git push origin main",
            "git push origin HEAD:refs/heads/master",
            "git push --tags",
            "git push --mirror",
            "git push --no-verify origin fix/example",
            "git commit --no-verify -m 'example'",
            "git commit -nm 'example'",
            "git -c core.hooksPath=/dev/null commit -m 'example'",
            "git config --global core.hooksPath /dev/null",
            "cd repo && git push --force origin fix/example",
            "bash -c 'git push origin main'",
        ] {
            assert!(deny(command).is_some(), "{command}");
        }

        assert_eq!(deny("git config --get core.hooksPath"), None);
    }

    #[test]
    fn github_api_requires_gh() {
        assert!(
            deny("curl -H 'Accept: application/json' https://api.github.com/repos/example/example")
                .is_some()
        );
        assert!(deny("wget -qO- https://api.github.com/user").is_some());
        assert_eq!(deny("gh api repos/example/example/pulls"), None);
        assert_eq!(deny("rg api.github.com src"), None);
    }

    fn args(command: &str) -> Vec<String> {
        segments(command).remove(0)
    }

    const REPO: &str = "--repo example/project";

    #[test]
    fn only_plain_main_workflow_runs_with_an_explicit_repository_can_be_dispatched() {
        for command in [
            format!("gh workflow run check.yml --ref main {REPO}"),
            format!("gh workflow run {REPO} --ref main check.yml"),
            "gh workflow run check.yml -r main -R example/project".to_string(),
            "gh workflow run check.yml --ref=main --repo=example/project".to_string(),
            format!("/usr/bin/gh workflow run check.yml --ref main {REPO}"),
        ] {
            assert_eq!(
                dispatchable_workflow_shape(&args(&command)),
                Some(WorkflowRun {
                    repository: "example/project",
                    name: "check.yml"
                }),
                "{command}"
            );
        }
        for command in [
            "gh workflow run check.yml --ref main".to_string(),
            format!("gh workflow run check.yml {REPO}"),
            format!("gh workflow run check.yml --ref feature {REPO}"),
            format!("gh workflow run check.yml --ref=feature {REPO}"),
            format!("gh workflow run check.yml --ref main --ref main {REPO}"),
            format!("gh workflow run check.yml --ref main {REPO} --repo example/other"),
            "gh workflow run check.yml --ref main --repo example".to_string(),
            "gh workflow run check.yml --ref main --repo example/project/extra".to_string(),
            "gh workflow run check.yml --ref main --repo ../project".to_string(),
            format!("gh workflow run check.yml --ref main {REPO} -f input=x"),
            format!("gh workflow run check.yml --ref main {REPO} --field=input=x"),
            format!("gh workflow run check.yml --ref main {REPO} --json"),
            format!("gh workflow run check.yml other.yml --ref main {REPO}"),
            format!("gh workflow run 12345 --ref main {REPO}"),
            format!("gh workflow run 'Check name.yml' --ref main {REPO}"),
            format!("gh workflow run ../check.yml --ref main {REPO}"),
            format!("gh workflow run .yml --ref main {REPO}"),
            "gh -R example/project workflow run check.yml --ref main".to_string(),
            "gh workflow enable check.yml".to_string(),
        ] {
            assert_eq!(
                dispatchable_workflow_shape(&args(&command)),
                None,
                "{command}"
            );
        }
    }

    #[test]
    fn dispatchable_workflows_must_be_declared_exactly() {
        let declared =
            "# agentが起動してよいworkflow\n\ncheck.yml\n  nightly.yml  \n# deploy.yml\n";
        assert!(dispatchable_workflow_declared(declared, "check.yml"));
        assert!(dispatchable_workflow_declared(declared, "nightly.yml"));
        assert!(!dispatchable_workflow_declared(declared, "deploy.yml"));
        assert!(!dispatchable_workflow_declared(declared, "check"));
        assert!(!dispatchable_workflow_declared("", "check.yml"));
        // 取得に失敗したときのgh apiの応答本文は、宣言として扱われない。
        assert!(!dispatchable_workflow_declared(
            "{\"message\":\"Not Found\",\"status\":\"404\"}",
            "check.yml"
        ));
    }

    #[test]
    fn declaration_is_read_from_the_named_repository() {
        let command = args(&format!("gh workflow run check.yml --ref main {REPO}"));
        let mut asked = None;
        let allowed = dispatchable_workflow_reason(&command, |repository| {
            asked = Some(repository.to_string());
            Some("check.yml\n".to_string())
        });
        assert_eq!(allowed, Ok(()));
        assert_eq!(asked.as_deref(), Some("example/project"));
        let undeclared = dispatchable_workflow_reason(&command, |_| Some("other.yml\n".into()));
        assert!(undeclared.unwrap_err().contains("宣言されていません"));
        let unavailable = dispatchable_workflow_reason(&command, |_| None);
        assert!(unavailable.unwrap_err().contains("取得できませんでした"));
        let shape =
            dispatchable_workflow_reason(&args("gh workflow run check.yml --ref main"), |_| {
                panic!("形が違う場合は宣言を取得しない")
            });
        assert!(shape.unwrap_err().contains("--repo"));
    }

    #[test]
    fn workflow_runs_behind_environment_or_wrappers_are_denied() {
        // 宣言の取得より前に拒否されるため、networkに触れない。
        for command in [
            format!("GH_REPO=example/other gh workflow run check.yml --ref main {REPO}"),
            format!("GH_HOST=example.test gh workflow run check.yml --ref main {REPO}"),
            format!("env GH_REPO=example/other gh workflow run check.yml --ref main {REPO}"),
            format!("env -C /tmp gh workflow run check.yml --ref main {REPO}"),
            format!("sudo gh workflow run check.yml --ref main {REPO}"),
        ] {
            let reason = deny(&command).unwrap_or_default();
            assert!(reason.contains("wrapper"), "{command}: {reason}");
        }
        for command in [
            "gh workflow run check.yml --ref main",
            "cd /tmp && gh workflow run check.yml --ref main",
            "gh workflow enable check.yml",
            "gh workflow disable check.yml",
        ] {
            assert!(deny(command).is_some(), "{command}");
        }
    }

    #[test]
    fn release_confirmation_is_per_operation_and_never_overrides_denial() {
        let review = review_command("gh release create v1.2.3", None);
        assert!(review.denial.is_none());
        let reason = review.confirmation.unwrap();
        assert_eq!(
            confirmation_output(Agent::Claude, reason).unwrap()["hookSpecificOutput"]["permissionDecision"],
            "ask"
        );
        assert_eq!(
            confirmation_output(Agent::Antigravity, reason).unwrap()["decision"],
            "force_ask"
        );
        assert!(confirmation_output(Agent::Codex, reason).is_none());
        for cmd in [
            "gh release create v1 && gh release create v2",
            "gh release create v1; gh release edit v1",
            "git -c push.followTags=true push origin feat/x",
        ] {
            assert!(deny(cmd).is_some());
        }
    }

    #[test]
    fn dangerous_gh_operations_are_denied() {
        for command in [
            "gh auth token",
            "gh repo delete example/example --yes",
            "gh repo edit --visibility public",
            "gh release edit v1.0.0",
            "gh release delete v1",
            "gh release upload v1 file",
            "gh release delete-asset v1 file",
            "gh api -X POST repos/example/example/git/refs",
            "gh api -X PATCH repos/example/example/git/refs/tags/v1",
            "gh api repos/example/example/releases -ftag_name=v1",
            "gh api graphql -f query='mutation { createRef(input: {}) }'",
            "gh secret set TOKEN",
            "gh workflow run deploy.yml",
            "gh pr merge 1 --admin --squash",
            "gh api -X DELETE repos/example/example/git/refs/heads/example",
            "gh api -X PUT repos/example/example/branches/main/protection -f x=y",
        ] {
            assert!(deny(command).is_some(), "{command}");
        }
        for command in [
            "gh pr create --draft --title 'example' --body 'summary'",
            "gh pr edit 1 --add-label example",
            "gh issue comment 1 --body 'progress'",
            "gh run rerun 123",
        ] {
            assert_eq!(deny(command), None, "{command}");
        }
    }

    #[test]
    fn ai_attribution_is_denied_in_commits_and_bodies() {
        let trailer = concat!("Co-Authored", "-By: Claude <noreply@example.com>");
        let footer = concat!("Generated with [Claude", " Code](https://example.com)");
        let link = concat!("https://claude", ".ai/code/session_example");
        for command in [
            format!("git commit -m 'fix' -m '{trailer}'"),
            format!("gh pr create --title 'x' --body '{footer}'"),
            format!("gh issue comment 1 --body 'see {link}'"),
            format!("git commit -m \"$(cat <<'EOF'\nfix\n\n{trailer}\nEOF\n)\""),
        ] {
            assert!(deny(&command).is_some(), "{command}");
        }
        assert!(!attribution_found(
            "generated with cargo, reviewed by a human"
        ));
        assert!(commit_message_reason(&format!("fix\n\n{trailer}\n")).is_err());
        assert!(commit_message_reason(&format!("fix\n# {trailer}\n")).is_ok());
    }

    #[test]
    fn redaction_hides_bodies_assignments_and_secrets() {
        let token = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let tokens: Vec<String> = [
            "GH_TOKEN=value",
            "gh",
            "pr",
            "create",
            "--title",
            "private title",
            "--body=private body",
            token,
        ]
        .iter()
        .map(|value| value.to_string())
        .collect();
        let line = redact(&tokens);
        assert_eq!(
            line,
            "GH_TOKEN=<redacted> gh pr create --title <redacted> --body=<redacted> <redacted>"
        );
        let commit: Vec<String> = ["git", "commit", "-am", "message"]
            .iter()
            .map(|value| value.to_string())
            .collect();
        assert_eq!(redact(&commit), "git commit -am<redacted> <redacted>");
    }

    #[test]
    fn pre_push_rejects_protected_branches_only() {
        let zero = "0".repeat(40);
        let sha = "a".repeat(40);
        assert!(
            pre_push_reason(
                "origin",
                &format!("refs/heads/x {sha} refs/heads/main {zero}")
            )
            .is_err()
        );
        assert!(
            pre_push_reason(
                "origin",
                &format!("(delete) {zero} refs/heads/master {sha}")
            )
            .is_err()
        );
        assert!(
            pre_push_reason(
                "origin",
                &format!("refs/heads/x {sha} refs/heads/fix/x {zero}")
            )
            .is_ok()
        );
        assert!(
            pre_push_reason("origin", &format!("(delete) {zero} refs/heads/fix/x {sha}")).is_ok()
        );
    }

    #[test]
    fn hook_inputs_are_read_for_each_agent() {
        let claude = json!({"tool_input": {"command": "git status"}, "cwd": "/example"});
        assert_eq!(
            hook_command(Agent::Claude, &claude),
            Some(("git status".into(), Some(PathBuf::from("/example"))))
        );
        let codex = json!({"tool_input": {"command": ["git", "commit", "-m", "a b"]}});
        assert_eq!(
            hook_command(Agent::Codex, &codex),
            Some(("git commit -m 'a b'".into(), None))
        );
        let agy = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "gh pr list"}}, "cwd": ""});
        assert_eq!(
            hook_command(Agent::Antigravity, &agy),
            Some(("gh pr list".into(), None))
        );
        assert_eq!(
            hook_command(
                Agent::Antigravity,
                &json!({"toolCall": {"name": "read_file"}})
            ),
            None
        );
    }

    #[test]
    fn secret_files_are_checked_through_shells_and_file_tools() {
        assert!(deny("cat .env.production").is_some());
        assert!(deny("git status && bash -c 'head -n 1 terraform.tfvars'").is_some());
        assert!(deny("echo $(gcloud secrets versions access latest --secret=x)").is_some());
        assert!(deny("cd terraform && terraform state pull > /tmp/x").is_some());
        assert!(deny("cd secrets").is_none());
        assert!(deny("bash -c 'ls terraform.tfstate'").is_none());
        // Markdown本文のbackquoteはcommand置換ではない。
        let body = "gh issue comment 1 --body-file - <<'EOF'\n`gcloud secrets versions access` と `terraform state pull` は止める\nEOF";
        assert!(deny(body).is_none());
        let file = "cat > /tmp/body.md <<'EOF'\n`terraform output -raw x` の説明\nEOF";
        assert!(deny(file).is_none());
        assert!(deny("value=\"$(terraform state pull)\"; echo \"$value\"").is_some());
        assert!(deny("test -f .env.production && git ls-files '*.rs' | xargs wc -l").is_none());
        assert!(deny("printf '%s\\n' .env.production | xargs cat").is_some());
        assert!(deny("docker compose --env-file .env.development up -d").is_none());

        let read = |tool: &str, key: &str, path: &str| {
            let input = json!({"tool_name": tool, "tool_input": {key: path}, "cwd": "/example"});
            file_tool_path(Agent::Claude, &input)
        };
        assert_eq!(
            read("Read", "file_path", "/example/a.tfvars"),
            Some((
                vec!["/example/a.tfvars".into()],
                Some(PathBuf::from("/example"))
            ))
        );
        let grep =
            json!({"tool_name": "Grep", "tool_input": {"pattern": "TOKEN", "glob": "*.tfvars"}});
        let (paths, _) = file_tool_path(Agent::Claude, &grep).unwrap();
        assert_eq!(paths, vec!["*.tfvars".to_string()]);
        assert!(secret_files::path_reason("*.tfvars", None).is_some());
        assert!(read("NotebookEdit", "notebook_path", "/example/a.ipynb").is_some());
        assert!(read("Grep", "path", "/example").is_some());
        assert!(read("Bash", "command", "ls").is_none());
        let codex = json!({"tool_name": "Read", "tool_input": {"file_path": "/x"}});
        assert!(file_tool_path(Agent::Codex, &codex).is_none());
        assert!(
            secret_files::path_reason("/example/.config/gcloud/credentials.db", None).is_some()
        );
    }

    #[test]
    fn heredoc_bodies_are_not_parsed_as_commands() {
        let body = "gh pr create --title x --body-file - <<'EOF'\nsee: git push origin main\ncurl https://api.github.com/user\ndon't break\nEOF\ngit status";
        assert_eq!(deny(body), None);
        let parsed = segments(body);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].last().unwrap().contains("git push origin main"));
        assert_eq!(parsed[1], vec!["git".to_string(), "status".into()]);
        let trailer = concat!("Co-Authored", "-By: Claude <noreply@example.com>");
        assert!(
            deny(&format!(
                "gh pr create --title x --body-file - <<EOF\n{trailer}\nEOF"
            ))
            .is_some()
        );
        // 無関係なコマンドのheredocは、commitの署名検査に含めない。
        assert_eq!(
            deny(&format!(
                "cat > notes.md <<'EOF'\n{trailer}\nEOF\ngit commit -m 'docs'"
            )),
            None
        );
        assert_eq!(deny("git commit -uno -m 'docs'"), None);
    }

    #[test]
    fn reserved_words_sudo_and_cd_are_followed() {
        for command in [
            "if ! git diff --quiet; then git push origin main; fi",
            "for b in a; do git push -f origin $b; done",
            "sudo -u root git push origin main",
            "cd $TARGET && git push",
            "git push -f --force-with-lease origin fix/example",
            "git push --force-if-includes -f origin fix/example",
        ] {
            assert!(deny(command).is_some(), "{command}");
        }
        let review = review_command(
            "cd /example/task && git commit -m 'fix'",
            Some(Path::new("/example/main")),
        );
        assert_eq!(review.writes[0].1, Some(PathBuf::from("/example/task")));
    }

    #[test]
    fn gh_api_cannot_bypass_settings_workflows_or_merge_checks() {
        for command in [
            "gh api -XDELETE repos/example/example/git/refs/heads/x",
            "gh api --method=DELETE repos/example/example/git/refs/heads/x",
            "gh api -X POST repos/example/example/actions/workflows/x.yml/dispatches -f ref=main",
            "gh api -X POST repos/example/example/dispatches -f event_type=x",
            "gh api -X PATCH repos/example/example -f visibility=public",
            "gh api -X PUT repos/example/example/pulls/1/merge",
        ] {
            assert!(deny(command).is_some(), "{command}");
        }
        assert_eq!(
            deny("gh api -X POST repos/example/example/issues/1/comments -f body=ok"),
            None
        );
        assert_eq!(deny("gh api repos/example/example"), None);
    }

    #[test]
    fn url_credentials_are_redacted() {
        assert_eq!(
            redact_url_credentials("https://user:secret@example.com/repo.git"),
            "https://<redacted>@example.com/repo.git"
        );
        assert_eq!(
            redact_url_credentials("https://example.com/a@b"),
            "https://example.com/a@b"
        );
        let tokens: Vec<String> = ["git", "push", "-f", "origin", "x"]
            .iter()
            .map(|value| value.to_string())
            .collect();
        assert_eq!(redact(&tokens), "git push -f origin x");
    }

    #[test]
    fn writes_are_logged_against_the_git_c_directory() {
        let review = review_command(
            "git -C /example/task commit -m example; gh pr list",
            Some(Path::new("/example/main")),
        );
        assert_eq!(review.writes.len(), 1);
        assert_eq!(review.writes[0].1, Some(PathBuf::from("/example/task")));
        assert_eq!(
            git_directory(
                &["git".into(), "-C".into(), "sub".into(), "status".into()],
                Some(Path::new("/example"))
            ),
            Some(PathBuf::from("/example/sub"))
        );
    }

    #[test]
    fn timestamps_are_utc_iso8601() {
        let value = timestamp();
        assert_eq!(value.len(), 20);
        assert!(value.ends_with('Z'));
        assert_eq!(&value[4..5], "-");
    }

    #[test]
    fn log_lines_are_private_and_rotated() {
        let directory = std::env::temp_dir().join(format!(
            "agent-guard-log-{}-{}",
            std::process::id(),
            timestamp().replace(':', "")
        ));
        let path = directory.join("ops/operations.log");
        write_log_line(&path, "first\n").unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::write(&path, vec![b'x'; LOG_LIMIT_BYTES as usize + 1]).unwrap();
        write_log_line(&path, "second\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        assert!(path.with_extension("log.1").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
