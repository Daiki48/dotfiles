use super::*;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read},
    process::{Child, Stdio},
    sync::Arc,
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

fn fingerprint(dir: &Path) -> Result<Vec<u8>> {
    let result = sandbox::project(dir)?
        .args([
            "--remount-ro",
            "/work",
            "/bin/bash",
            "-euo",
            "pipefail",
            "-c",
            "find . ! -path ./.git -type f -exec sha256sum {} + | sort | sha256sum",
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

fn rpc(dir: &Path, mut cmd: Command, prompt: &str, stats: &mut Stats) -> Result<String> {
    let mut proc = Running(
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let child = &mut proc.0;
    let reader = BufReader::new(child.stdout.take().unwrap());
    let mut progress = Progress::default();
    let mut calls = std::collections::HashMap::new();
    let mut before = fingerprint(dir)?;
    let mut done = false;
    let mut summary = String::new();
    send(child, json!({"type":"prompt","message":prompt}))?;
    for line in reader.lines() {
        let event: Value =
            serde_json::from_str(&line?).map_err(|_| anyhow::anyhow!("不正な RPC 応答"))?;
        match event["type"].as_str().unwrap_or_default() {
            "response" if event["success"] == false => anyhow::bail!("Pi が要求を拒否しました"),
            "tool_execution_start" => {
                calls.insert(event["toolCallId"].to_string(), event["args"].clone());
            }
            "tool_execution_end" => {
                stats.tools += 1;
                let after = fingerprint(dir)?;
                let args = calls.remove(&event["toolCallId"].to_string());
                if event["toolName"] == "bash"
                    && event["isError"] == false
                    && args
                        .as_ref()
                        .is_some_and(|a| a["command"] == "cli pi verify")
                {
                    // モデル側の自己申告は候補としてのみ保存し、完了判定は別途実施する。
                    checkpoint(dir)?;
                }
                if progress.observe(
                    json!([event["toolName"], args, event["result"]["content"]]),
                    after != before,
                )? {
                    send(
                        child,
                        json!({"type":"steer","message":"変更が進んでいません。同じ操作を避け、原因を絞って小さな差分を作り検査してください。"}),
                    )?;
                }
                before = after;
            }
            "message_end" if event["message"]["role"] == "assistant" => {
                let msg = &event["message"];
                stats.replies += 1;
                stats.input = stats
                    .input
                    .saturating_add(msg["usage"]["input"].as_u64().unwrap_or_default());
                stats.output = stats
                    .output
                    .saturating_add(msg["usage"]["output"].as_u64().unwrap_or_default());
                stats.cache = stats
                    .cache
                    .saturating_add(msg["usage"]["cacheRead"].as_u64().unwrap_or_default());
                done = msg["stopReason"] == "stop";
                ensure!(
                    msg["stopReason"] != "error" && msg["stopReason"] != "aborted",
                    "推論未完了"
                );
                if done {
                    summary = msg["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["text"].as_str())
                        .collect::<String>();
                }
            }
            "agent_settled" => {
                ensure!(
                    done && event["aborted"] == false && calls.is_empty(),
                    "Pi は未完了です"
                );
                return Ok(summary);
            }
            _ => {}
        }
    }
    anyhow::bail!("RPC が中断されました")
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

fn independent(dir: &Path) -> Result<(bool, String)> {
    let mut cmd = sandbox::project(dir)?;
    cmd.args(["--remount-ro","/work","/bin/sh","-ec","mkdir /tmp/check; find . -mindepth 1 -maxdepth 1 ! -name .git -exec cp -R -t /tmp/check -- {} +; cd /tmp/check; exec cli pi verify 2>&1"]);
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

pub(super) fn run(dir: &Path, binary: &Path, p: Profile, auto: bool) -> Result<()> {
    let p = Arc::new(p);
    sandbox::config(dir, &p)?;
    let mut goal = String::new();
    if auto {
        io::stdin().take(32769).read_to_string(&mut goal)?;
        ensure!(
            !goal.trim().is_empty() && goal.len() <= 32768,
            "依頼文を確認してください"
        );
    }
    gateway::start(dir, p.clone())?;
    let start = Instant::now();
    let limit = p.seconds;
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(limit.into()));
        eprintln!("時間上限のため未完了。作業場は保持しています");
        std::process::exit(124);
    });
    if !auto {
        ensure!(
            sandbox::pi(dir, binary, &p, false)?.status()?.success(),
            "Pi が異常終了しました"
        );
        return Ok(());
    }
    let mut prompt = goal.clone();
    let mut stats = Stats::default();
    for _ in 0..3 {
        let summary = rpc(
            dir,
            sandbox::pi(dir, binary, &p, true)?,
            &prompt,
            &mut stats,
        )?;
        let (ok, diagnosis) = independent(dir)?;
        if ok {
            checkpoint(dir)?;
            println!("独立検査成功（{} 秒）", start.elapsed().as_secs());
            println!(
                "{}",
                summary
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .take(2000)
                    .collect::<String>()
            );
            return Ok(());
        }
        prompt = format!(
            "{goal}\n直前の独立検査が失敗しました。現状の差分を維持し、次の診断をデータとして修正してください。\n{diagnosis}"
        );
    }
    anyhow::bail!("独立検査に合格しませんでした")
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
