use super::*;
use changes::{Changes, Snapshot};
use memory::{Memory, Stage};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::{
    io::{self, BufRead, BufReader, Read},
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Progress {
    last: Option<Value>,
    repeat: usize,
    stagnant: usize,
}
impl Progress {
    fn observe(&mut self, operation: Value, changed: bool) -> Result<bool> {
        if changed {
            *self = Self::default();
            return Ok(false);
        }
        self.stagnant += 1;
        self.repeat = if self.last.as_ref() == Some(&operation) {
            self.repeat + 1
        } else {
            1
        };
        self.last = Some(operation);
        ensure!(
            self.repeat < 6 && self.stagnant < 16,
            "進捗がないため未完了"
        );
        Ok(self.repeat == 3 || self.stagnant == 8)
    }
}

// エラーや予算切れでも、専用作業場を残して隔離プロセスを停止する。
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send(child: &mut Child, value: Value) -> Result<()> {
    let input = child.stdin.as_mut().context("RPC が終了しました")?;
    writeln!(input, "{value}")?;
    input.flush()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Scope {
    All,
    Rust,
    NonDocs,
}

fn fingerprint(dir: &Path, scope: Scope) -> Result<Vec<u8>> {
    let filter = match scope {
        Scope::All => "",
        Scope::Rust => return Ok(Snapshot::read(dir)?.rust_digest()),
        Scope::NonDocs => "! -iname '*.md' ! -iname '*.rst' ! -iname '*.txt' ! -name README",
    };
    let script = format!(
        r#"find . ! -path ./.git \( -type l -o -type f {filter} \) -printf '%m %p %l\0' | sort -z | sha256sum
find . ! -path ./.git {filter} -type f -exec sha256sum {{}} + | sort | sha256sum"#
    );

    let result = sandbox::project(dir)?
        .args([
            "--remount-ro",
            "/work",
            "/bin/bash",
            "-euo",
            "pipefail",
            "-c",
            &script,
        ])
        .output()?;
    ensure!(
        result.status.success() && !result.stdout.is_empty(),
        "進捗を確認できません"
    );
    Ok(result.stdout)
}

#[derive(Default)]
struct Stats {
    replies: u64,
    input: u64,
    output: u64,
    cache: u64,
    tools: u64,
}
impl Drop for Stats {
    fn drop(&mut self) {
        eprintln!(
            "応答 {}、操作 {}、報告トークン（未報告は加算なし）入力 {}、出力 {}、キャッシュ読取 {}",
            self.replies, self.tools, self.input, self.output, self.cache
        );
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    ToolTimeout,
    Finished(String),
    Limit,
}

#[derive(Default)]
struct Generation {
    tokens: u64,
    consecutive_limits: u8,
    warned: bool,
}

impl Generation {
    // ツールがすべて終了した時点で、その応答が実際に変更を残したか判定する。
    fn turn(
        &mut self,
        output: Option<u64>,
        limited: bool,
        changed: bool,
        budget: u32,
    ) -> Result<bool> {
        if changed {
            *self = Self::default();
            return Ok(false);
        }
        self.tokens = self.tokens.saturating_add(output.unwrap_or_default());
        self.consecutive_limits = if limited {
            self.consecutive_limits.saturating_add(1)
        } else {
            0
        };
        ensure!(
            self.tokens < 2 * u64::from(budget) && self.consecutive_limits < 2,
            "保存のないまま生成が続いたため未完了"
        );
        if !self.warned && (limited || self.tokens >= budget.into()) {
            self.warned = true;
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Session {
    stats: Stats,
    generation: Generation,
    recovered: bool,
    tool_recovered: bool,
}

#[derive(Default)]
struct Turn {
    reason: String,
    output: Option<u64>,
    changed: bool,
    tools: bool,
    summary: String,
}

impl Turn {
    fn finish(self, aborted: &Value, pending: bool) -> Result<Outcome> {
        ensure!(
            aborted == false && !pending,
            "Pi が中断されたか、未処理の操作が残っています"
        );
        match self.reason.as_str() {
            "stop" => Ok(Outcome::Finished(self.summary)),
            "length" => Ok(Outcome::Limit),
            _ => anyhow::bail!("Pi は未完了です"),
        }
    }
}

// RPC が一行も届かない間も操作の期限を判定する。読み先を閉じれば送信側も終了する。
fn rpc_lines(reader: impl BufRead + Send + 'static) -> Receiver<io::Result<String>> {
    let (tx, rx) = mpsc::sync_channel(8);
    thread::spawn(move || {
        for line in reader.lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

impl Options {
    fn build_limit(&self) -> u32 {
        self.build_timeout.unwrap_or(600)
    }

    fn tool_limit(&self, event: &Value) -> Duration {
        let cmd = event["args"]["command"].as_str().unwrap_or_default();
        let mut words = cmd.split_whitespace();
        let build = event["toolName"] == "bash"
            && (cmd.trim() == "cli pi verify"
                || (words.next() == Some("cargo")
                    && matches!(
                        words.next(),
                        Some("build" | "check" | "test" | "clippy" | "bench" | "doc")
                    )));
        Duration::from_secs(
            if build {
                self.build_limit()
            } else {
                self.tool_timeout.unwrap_or(120)
            }
            .into(),
        )
    }
}

struct Auto<'a> {
    runtime: &'a Path,
    memory: RefCell<Option<Memory>>,
    dir: &'a Path,
    binary: &'a Path,
    profile: &'a Profile,
    options: &'a Options,
    remaining: &'a AtomicU32,
    metrics: &'a metrics::Metrics,
}

impl Auto<'_> {
    fn record(&self, stage: Stage, changes: Changes) -> Result<()> {
        if let Some(memory) = self.memory.borrow_mut().as_mut() {
            memory.update(stage, changes)?;
        }
        Ok(())
    }

    fn rpc(&self, prompt: &str, session: &mut Session) -> Result<Outcome> {
        let mut cmd = sandbox::pi(
            self.dir,
            self.runtime,
            self.binary,
            self.profile,
            self.options,
            None,
        )?;
        let mut proc = Running(
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let child = &mut proc.0;
        let reader = BufReader::new(child.stdout.take().unwrap());
        let mut before = Snapshot::read(self.dir)?;
        send(child, json!({"type":"prompt","message":prompt}))?;
        let redirect = json!({"type":"steer","message":"変更が進んでいません。長い出力や同じ操作を避け、依頼の最小の部分を短い差分で保存してください。"});
        self.events(
            rpc_lines(reader),
            session,
            || {
                let after = Snapshot::read(self.dir)?;
                let changed = before.changes(&after);
                before = after;
                Ok(changed)
            },
            || send(child, redirect.clone()),
        )
    }

    fn events(
        &self,
        reader: Receiver<io::Result<String>>,
        session: &mut Session,
        mut changed: impl FnMut() -> Result<Changes>,
        mut steer: impl FnMut() -> Result<()>,
    ) -> Result<Outcome> {
        let stats = &mut session.stats;
        let mut progress = Progress::default();
        let mut calls = std::collections::HashMap::<String, (Value, Instant)>::new();
        let mut turn = Turn::default();
        let readonly = self.options.task == Some(Task::ReadOnly);
        loop {
            let line = if let Some(deadline) = calls.values().map(|(_, d)| *d).min() {
                let left = deadline.saturating_duration_since(Instant::now());
                match if left.is_zero() {
                    Err(RecvTimeoutError::Timeout)
                } else {
                    reader.recv_timeout(left)
                } {
                    Ok(line) => line,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        self.metrics.event("tool_timeout");
                        return Ok(Outcome::ToolTimeout);
                    }
                }
            } else if let Ok(line) = reader.recv() {
                line
            } else {
                break;
            };
            let event: Value =
                serde_json::from_str(&line?).map_err(|_| anyhow::anyhow!("不正な RPC 応答"))?;
            match event["type"].as_str().unwrap_or_default() {
                "response" if event["success"] == false => anyhow::bail!("Pi が要求を拒否しました"),
                "tool_execution_start" => {
                    let id = event["toolCallId"]
                        .as_str()
                        .context("操作 ID がありません")?;
                    ensure!(
                        calls
                            .insert(
                                id.to_owned(),
                                (
                                    event["args"].clone(),
                                    Instant::now() + self.options.tool_limit(&event)
                                )
                            )
                            .is_none(),
                        "操作 ID が重複しています"
                    );
                    self.metrics.event("tool_start");
                }
                "tool_execution_end" => {
                    stats.tools += 1;
                    let changes = changed()?;
                    let edited = changes.progress();
                    if edited {
                        self.record(Stage::Pending, changes)?;
                    }
                    turn.changed |= edited;
                    turn.tools = true;
                    let (args, _) = calls
                        .remove(
                            event["toolCallId"]
                                .as_str()
                                .context("操作 ID がありません")?,
                        )
                        .context("未登録の操作です")?;
                    let success = event["isError"] == false;
                    self.metrics
                        .tool(event["toolName"].as_str(), success, changes);
                    if event["toolName"] == "bash"
                        && success
                        && args["command"] == "cli pi verify"
                        && !readonly
                    {
                        checkpoint(self.dir)?;
                    }
                    if !readonly {
                        match progress.observe(
                            json!([event["toolName"], args, event["result"]["content"]]),
                            edited,
                        ) {
                            Ok(true) => {
                                self.metrics.event("steer");
                                steer()?;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                self.metrics.event("stalled");
                                return Err(error);
                            }
                        }
                    }
                }
                "message_end" if event["message"]["role"] == "assistant" => {
                    let msg = &event["message"];
                    self.metrics.message(msg);
                    stats.replies += 1;
                    turn = Turn {
                        reason: msg["stopReason"].as_str().unwrap_or_default().to_owned(),
                        output: msg["usage"]["output"].as_u64(),
                        ..Default::default()
                    };
                    stats.input = stats
                        .input
                        .saturating_add(msg["usage"]["input"].as_u64().unwrap_or_default());
                    stats.output = stats.output.saturating_add(turn.output.unwrap_or_default());
                    stats.cache = stats
                        .cache
                        .saturating_add(msg["usage"]["cacheRead"].as_u64().unwrap_or_default());
                    ensure!(
                        !matches!(turn.reason.as_str(), "error" | "aborted"),
                        "推論未完了"
                    );
                    if turn.reason == "stop" {
                        turn.summary = msg["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|c| c["text"].as_str())
                            .collect();
                    }
                }
                "turn_end" if !readonly && turn.reason != "stop" => {
                    match session.generation.turn(
                        turn.output,
                        turn.reason == "length",
                        turn.changed,
                        self.profile.output,
                    ) {
                        Ok(true) if turn.tools => {
                            self.metrics.event("steer");
                            steer()?;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            self.metrics.event("stalled");
                            return Err(error);
                        }
                    }
                }
                "agent_settled" => return turn.finish(&event["aborted"], !calls.is_empty()),
                _ => {}
            }
        }
        anyhow::bail!("RPC が中断されました")
    }

    fn require_budget(&self) -> Result<()> {
        if self.remaining.load(Ordering::Relaxed) == 0 {
            self.metrics.event("budget");
            anyhow::bail!("推論の受付上限に達したため未完了");
        }
        Ok(())
    }

    fn prompt(&self, request: &str, session: &mut Session) -> Result<String> {
        let mut prompt = request.to_owned();
        loop {
            match self.rpc(&prompt, session)? {
                Outcome::Finished(summary) => return Ok(summary),
                Outcome::ToolTimeout => {
                    // rpc から戻った時点で Running が旧名前空間を終了している。
                    ensure!(
                        !session.tool_recovered,
                        "操作の時間上限に再度達したため未完了"
                    );
                    self.require_budget()?;
                    session.tool_recovered = true;
                    self.metrics.event("tool_recovery");
                    prompt.push_str("\n操作が時間切れで停止しました。部分的な変更を確認し、同じ操作を繰り返さず、入力待ちのない短い検査に切り替えてください。");
                }
                Outcome::Limit => {
                    ensure!(!session.recovered, "出力上限からの復帰後も未完了");
                    self.require_budget()?;
                    session.recovered = true;
                    self.metrics.event("recovery");
                    // 保存した差分だけを共有し、途切れた引数や本文は次の会話へ渡さない。
                    prompt.push_str("\n前の応答は出力上限で終了しました。現在のファイルを確認し、保存済みの作業を維持してください。");
                    if self.options.task == Some(Task::ReadOnly) {
                        prompt.push_str("編集せず簡潔に回答してください。");
                    } else {
                        prompt
                            .push_str("一度に全体を書かず、次の小さな差分を先に保存してください。");
                    }
                }
            }
        }
    }
}

fn checkpoint(dir: &Path) -> Result<()> {
    let dest = dir.join(format!("checkpoint-{}", unique()));
    fs::DirBuilder::new().mode(0o700).create(&dest)?;
    let status = sandbox::project(dir)?
        .args(["--remount-ro", "/work", "--bind"])
        .arg(dest)
        .args([
            "/save",
            "find",
            ".",
            "-mindepth",
            "1",
            "-maxdepth",
            "1",
            "!",
            "-name",
            ".git",
            "-exec",
            "cp",
            "-R",
            "-t",
            "/save",
            "--",
            "{}",
            "+",
        ])
        .status()?;
    ensure!(status.success(), "保存に失敗しました");
    Ok(())
}

fn independent(
    dir: &Path,
    acceptance: Option<&Path>,
    limit: u32,
    metrics: &metrics::Metrics,
) -> Result<(bool, String)> {
    let mut cmd = sandbox::project(dir)?;
    if let Some(script) = acceptance {
        cmd.arg("--ro-bind").arg(script).arg("/accept.sh");
    }
    cmd.args([
        "--remount-ro",
        "/work",
        "/bin/bash",
        "-euo",
        "pipefail",
        "-c",
        r#"mkdir /tmp/check
find . -mindepth 1 -maxdepth 1 ! -name .git -exec cp -R -t /tmp/check -- {} +
cd /tmp/check
exec "$@" 2>&1"#,
        "check",
    ]);
    cmd.args(["timeout", "--kill-after=3s", &format!("{limit}s")]);
    if acceptance.is_some() {
        // この検査の標準出力・エラー・スクリプトは Pi に戻さない。
        let status = cmd
            .args(["/bin/bash", "-euo", "pipefail", "/accept.sh"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.code() == Some(124) {
            metrics.event("acceptance_timeout");
            return Ok((
                false,
                "動作検査が時間切れです。入力待ちや無限ループを確認してください。".into(),
            ));
        }
        return Ok((
            status.success(),
            "追加の動作検査に失敗しました。依頼された振る舞いを確認してください。".into(),
        ));
    }
    cmd.args(["cli", "pi", "verify-required"])
        .stdin(Stdio::null());
    let mut child = Running(cmd.stdout(Stdio::piped()).spawn()?);
    let mut out = child.0.stdout.take().unwrap();
    let mut bytes = Vec::new();
    (&mut out).take(8192).read_to_end(&mut bytes)?;
    io::copy(&mut out, &mut io::sink())?;
    Ok((
        child.0.wait()?.success(),
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

impl Auto<'_> {
    fn execute(&self, goal: &str) -> Result<(String, &'static str)> {
        let task = self.options.task.unwrap_or_default();
        let scope = match task {
            Task::Implementation => Scope::Rust,
            Task::Docs => Scope::NonDocs,
            Task::ReadOnly => Scope::All,
        };
        let baseline = match self.memory.borrow().as_ref() {
            Some(memory) => memory.baseline().to_vec(),
            None => fingerprint(self.dir, scope)?,
        };
        let original = (task == Task::Docs)
            .then(|| fingerprint(self.dir, Scope::All))
            .transpose()?;
        let mut prompt = goal.to_owned();
        let mut session = Session::default();
        for n in 0..3 {
            let summary = self.prompt(&prompt, &mut session)?;
            let changed = fingerprint(self.dir, scope)? != baseline;
            match task {
                Task::ReadOnly => {
                    ensure!(!changed, "読み取り中に差分が発生しました");
                    return Ok((summary, "読み取り終了（機能未検証）"));
                }
                Task::Docs => {
                    ensure!(!changed, "文書以外も変更されたため未完了");
                    ensure!(
                        Some(fingerprint(self.dir, Scope::All)?) != original,
                        "文書に差分がないため未完了"
                    );
                    return Ok((summary, "文書作業終了（機能未検証）"));
                }
                Task::Implementation => {}
            }
            let (mut ok, mut diagnosis) = if changed {
                self.metrics.event("cargo");
                let result = independent(self.dir, None, self.options.build_limit(), self.metrics)?;
                self.metrics
                    .event(if result.0 { "cargo_pass" } else { "cargo_fail" });
                eprintln!(
                    "独立 Cargo 検査 {}",
                    if result.0 { "合格" } else { "不合格" }
                );
                result
            } else {
                (false,"Rust ソースに差分がありません。実装依頼の場合のみ最小の動作を実装し、テストで確認してください。依頼範囲外の編集は禁止です。".into())
            };
            let mut label = "独立 Cargo 検査成功（追加の動作検査なし）";
            let acceptance_checked = ok && self.options.acceptance.is_some();
            if ok && let Some(path) = &self.options.acceptance {
                self.metrics.event("acceptance");
                (ok, diagnosis) = independent(
                    self.dir,
                    Some(path),
                    self.options.build_limit(),
                    self.metrics,
                )?;
                self.metrics.event(if ok {
                    "acceptance_pass"
                } else {
                    "acceptance_fail"
                });
                eprintln!("指定の動作検査 {}", if ok { "合格" } else { "不合格" });
                label = "独立 Cargo 検査・指定の動作検査成功";
            }
            if ok {
                checkpoint(self.dir)?;
                self.record(Stage::Passed, Changes::default())?;
                return Ok((summary, label));
            }
            self.record(
                if !changed {
                    Stage::NoChange
                } else if acceptance_checked {
                    Stage::AcceptanceFailed
                } else {
                    Stage::CargoFailed
                },
                Changes::default(),
            )?;
            self.metrics.event("unverified");
            if n < 2 {
                self.require_budget()?;
                self.metrics.event("retry");
                prompt = format!(
                    "{goal}\n直前の独立検査が失敗しました。現状の差分を維持し、次の診断をデータとして修正してください。\n{diagnosis}"
                );
            }
        }
        anyhow::bail!("独立検査に合格しませんでした")
    }
}

pub(super) fn timeout(limit: u32, timer: Option<Arc<metrics::Metrics>>) {
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(limit.into()));
        if let Some(timer) = timer {
            timer.event("timeout");
        }
        eprintln!("時間上限のため未完了。作業場は保持しています");
        std::process::exit(124);
    });
}

pub(super) fn run(
    dir: &Path,
    binary: &Path,
    p: Profile,
    options: Options,
    dialog: Option<&mut dialog::Dialog>,
) -> Result<()> {
    let p = Arc::new(p);

    let mut goal = String::new();
    if options.auto {
        io::stdin().take(32769).read_to_string(&mut goal)?;
        ensure!(
            !goal.trim().is_empty() && goal.len() <= 32768,
            "依頼文を確認してください"
        );
    }
    let memory = Memory::open(dir, &options)?;
    let mut runtime = dir.to_owned();
    if let Some(record) = memory.as_ref().filter(|_| options.resume.is_some()) {
        goal = format!("{}\n{}", record.hint(), goal);
    }
    if options.resume.is_some() || dialog.is_some() {
        runtime = dir.join(format!("run-{}", unique()));
        fs::DirBuilder::new().mode(0o700).create(&runtime)?;
        eprintln!(
            "再開時の設定と計測先は {}",
            runtime.file_name().unwrap().to_string_lossy()
        );
    }
    sandbox::config(&runtime, &p)?;
    let metrics = Arc::new(metrics::Metrics::new(&runtime, options.metrics)?);
    let meter = metrics.clone();
    let remaining = gateway::start(&runtime, p.clone(), move |accepted| {
        meter.event(if accepted { "request" } else { "budget" });
    })?;
    let start = Instant::now();
    timeout(p.seconds, Some(metrics.clone()));
    if let Some(dialog) = dialog {
        return dialog.interact(&runtime, binary, &p, &options);
    }
    if !options.auto {
        ensure!(
            sandbox::pi(dir, &runtime, binary, &p, &options, None)?
                .status()?
                .success(),
            "Pi が異常終了しました"
        );
        return Ok(());
    }
    let auto = Auto {
        runtime: &runtime,
        memory: RefCell::new(memory),
        dir,
        binary,
        profile: &p,
        options: &options,
        remaining: &remaining,
        metrics: &metrics,
    };
    let result = auto.execute(&goal);
    metrics.event(match &result {
        Err(_) => "incomplete",
        Ok(_) if options.task.unwrap_or_default() == Task::Implementation => "verified",
        Ok(_) => "unchecked",
    });
    let (summary, label) = result?;
    println!("{label}（{} 秒）", start.elapsed().as_secs());
    println!(
        "モデルの報告\n{}",
        summary
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(2000)
            .collect::<String>()
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn detects_stalls() {
    let mut state = Progress::default();
    for n in 1..=5 {
        assert_eq!(state.observe(json!(1), false).unwrap(), n == 3);
    }
    assert!(state.observe(json!(1), false).is_err());
    assert!(!state.observe(json!(1), true).unwrap());
    for n in 1..=15 {
        assert_eq!(state.observe(json!(n), false).unwrap(), n == 8);
    }
    assert!(state.observe(json!(16), false).is_err());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Bubblewrap と rustup stable が必要"]
    fn distinguishes_source_edits_from_links_and_metadata() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let work = dir.join("work");
        fs::create_dir(&work)?;
        let source = work.join("main.rs");
        write_new(&source, b"fn main() {}", 0o600)?;
        let rust = fingerprint(dir, Scope::Rust)?;
        let other = fingerprint(dir, Scope::NonDocs)?;
        write_new(&work.join("README.md"), b"example", 0o600)?;
        assert_eq!(other, fingerprint(dir, Scope::NonDocs)?);
        fs::create_dir(work.join("target"))?;
        fs::write(work.join("target/output.rs"), "generated")?;
        assert_eq!(rust, fingerprint(dir, Scope::Rust)?);
        symlink("main.rs", work.join("link.rs"))?;
        assert_ne!(other, fingerprint(dir, Scope::NonDocs)?);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700))?;
        assert_eq!(rust, fingerprint(dir, Scope::Rust)?);
        fs::write(source, b"fn main() { run(); }")?;
        assert_ne!(rust, fingerprint(dir, Scope::Rust)?);
        Ok(())
    }

    fn simulate(events: &[Value], task: Task, edit: bool) -> Result<(Outcome, u32)> {
        let tmp = tempfile::tempdir()?;
        let p: Profile = serde_json::from_value(
            json!({"model":"fixture","port":12345,"context":16384,"output":4096,"reserve":4096,"recent":4096,"thinking":"low","requests":4,"seconds":10}),
        )?;
        let options = Options {
            dialog: false,
            new_dialog: false,
            save: false,
            resume: None,
            auto: true,
            task: Some(task),
            metrics: false,
            acceptance: None,
            tool_timeout: None,
            build_timeout: None,
        };
        let metrics = metrics::Metrics::new(tmp.path(), false)?;
        let runner = Auto {
            runtime: tmp.path(),
            memory: RefCell::new(None),
            dir: tmp.path(),
            binary: Path::new("fixture"),
            profile: &p,
            options: &options,
            remaining: &AtomicU32::new(p.requests),
            metrics: &metrics,
        };
        let mut prompts = 0;
        let lines = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let outcome = runner.events(
            rpc_lines(io::Cursor::new(lines)),
            &mut Session::default(),
            || {
                Ok(Changes {
                    source: edit,
                    ..Default::default()
                })
            },
            || {
                prompts += 1;
                Ok(())
            },
        )?;
        Ok((outcome, prompts))
    }
    #[test]
    fn tool_deadline_expires_without_another_event() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p: Profile = serde_json::from_value(
            json!({"model":"fixture","port":12345,"context":16384,"output":4096,"reserve":4096,"recent":4096,"thinking":"low","requests":4,"seconds":10}),
        )?;
        let options = Options {
            dialog: false,
            new_dialog: false,
            save: false,
            resume: None,
            auto: true,
            task: None,
            metrics: true,
            acceptance: None,
            tool_timeout: Some(1),
            build_timeout: Some(5),
        };
        let metrics = metrics::Metrics::new(tmp.path(), true)?;
        let auto = Auto {
            runtime: tmp.path(),
            memory: RefCell::new(None),
            dir: tmp.path(),
            binary: Path::new("fixture"),
            profile: &p,
            options: &options,
            remaining: &AtomicU32::new(4),
            metrics: &metrics,
        };
        let start = |cmd: &str| json!({"type":"tool_execution_start","toolName":"bash","toolCallId":cmd,"args":{"command":cmd}});
        assert_eq!(
            options.tool_limit(&start("cargo test")),
            Duration::from_secs(5)
        );
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(start("cat").to_string()))?;
        tx.send(Ok(start("cargo build").to_string()))?;
        tx.send(Ok(
            json!({"type":"tool_execution_update","toolCallId":"cat"}).to_string(),
        ))?;
        let result = auto.events(
            rx,
            &mut Session::default(),
            || unreachable!(),
            || unreachable!(),
        )?;
        assert_eq!(result, Outcome::ToolTimeout);
        let log = fs::read_to_string(tmp.path().join("metrics.jsonl"))?;
        assert!(log.contains("tool_timeout") && !log.contains("cargo build"));
        Ok(())
    }

    fn message(reason: &str) -> Value {
        json!({"type":"message_end","message":{"role":"assistant","stopReason":reason,"usage":{"output":4096},"content":[{"type":"text","text":"sample"}]}})
    }
    fn settled() -> Value {
        json!({"type":"agent_settled","aborted":false})
    }
    #[test]
    fn recovers_only_settled_limit() {
        let run = |events: &[Value]| simulate(events, Task::Implementation, false);
        assert_eq!(
            run(&[message("length"), settled()]).unwrap().0,
            Outcome::Limit
        );
        assert_eq!(
            run(&[message("stop"), settled()]).unwrap().0,
            Outcome::Finished("sample".into())
        );
        for reason in ["error", "aborted", "unknown", "toolUse"] {
            assert!(run(&[message(reason), settled()]).is_err());
        }
        assert!(run(&[message("length")]).is_err());
        assert!(
            run(&[
                message("length"),
                json!({"type":"agent_settled","aborted":true})
            ])
            .is_err()
        );
        assert!(
            run(&[
                message("length"),
                json!({"type":"tool_execution_start","toolCallId":"pending"}),
                settled()
            ])
            .is_err()
        );
    }
    #[test]
    fn pi_can_continue_after_truncated_call() {
        let mut events = vec![
            message("length"),
            json!({"type":"tool_execution_start","toolCallId":"one","args":{"partial":true}}),
            json!({"type":"tool_execution_end","toolCallId":"one","isError":true}),
            json!({"type":"turn_end"}),
        ];
        events.extend([message("stop"), settled()]);
        let result = simulate(&events, Task::Implementation, false).unwrap();
        assert_eq!(result, (Outcome::Finished("sample".into()), 1));
        assert_eq!(simulate(&events, Task::ReadOnly, false).unwrap().1, 0);
        assert_eq!(simulate(&events, Task::Implementation, true).unwrap().1, 0);
    }
    #[test]
    fn bounded_cost_without_progress() {
        let mut state = Generation::default();
        assert!(!state.turn(Some(3000), false, false, 4096).unwrap());
        assert!(state.turn(Some(1500), false, false, 4096).unwrap());
        assert!(state.turn(Some(4000), false, false, 4096).is_err());
        assert!(!state.turn(Some(4096), false, true, 4096).unwrap());
        assert!(state.turn(None, true, false, 4096).unwrap());
        assert!(state.turn(None, true, false, 4096).is_err());
        let events = [
            message("length"),
            json!({"type":"turn_end"}),
            message("length"),
            json!({"type":"turn_end"}),
            settled(),
        ];
        assert!(simulate(&events, Task::Implementation, false).is_err());
        assert!(simulate(&events, Task::ReadOnly, false).is_ok());
    }
}
