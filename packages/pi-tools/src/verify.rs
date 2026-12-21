use super::*;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader},
    process::Stdio,
};

fn diagnostic(line: &str) -> Option<String> {
    let msg: Value = serde_json::from_str(line).ok()?;
    let diag = &msg["message"];
    if diag["level"] != "error" {
        return None;
    }
    let site = diag["spans"]
        .as_array()?
        .iter()
        .find(|s| s["is_primary"] == true)?;
    Some(
        format!(
            "{}:{} {} {}",
            site["file_name"].as_str()?,
            site["line_start"],
            diag["code"]["code"].as_str().unwrap_or(""),
            diag["message"].as_str()?
        )
        .chars()
        .take(400)
        .collect(),
    )
}

pub(super) fn check() -> Result<()> {
    ensure!(Path::new("Cargo.toml").is_file(), "Cargo.toml がありません");
    for args in [
        &["check", "--all-targets", "--message-format=json"][..],
        &["fmt", "--all", "--", "--check"],
        &[
            "clippy",
            "--all-targets",
            "--message-format=json",
            "--",
            "-D",
            "warnings",
        ],
        &["test", "--workspace", "--message-format=json"],
    ] {
        let mut child = Command::new("cargo")
            .arg("--offline")
            .args(args)
            .stdout(Stdio::piped())
            .spawn()?;
        let mut errors = BTreeSet::new();
        let mut artifact = false;
        let mut finished = false;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line?;
            if let Some(error) = diagnostic(&line) {
                if errors.len() < 8 {
                    errors.insert(error);
                }
            } else if let Ok(v) = serde_json::from_str::<Value>(&line) {
                artifact |= v["reason"] == "compiler-artifact"
                    && v["filenames"].as_array().is_some_and(|a| {
                        a.iter()
                            .any(|x| x.as_str().is_some_and(|f| Path::new(f).is_file()))
                    });
                finished |= v["reason"] == "build-finished" && v["success"] == true;
            } else if args[0] == "fmt" || args[0] == "test" {
                println!("{}", line.chars().take(300).collect::<String>());
            }
        }
        let status = child.wait()?;
        for e in errors {
            println!("{e}");
        }
        ensure!(
            status.success() && (args[0] == "fmt" || (artifact && finished)),
            "cargo {} の検査失敗",
            args[0]
        );
        println!("cargo {} 成功", args[0]);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn limits_diagnostics() {
    assert_eq!(diagnostic(r#"{"message":{"level":"error","code":{"code":"E0308"},"message":"型不一致","spans":[{"is_primary":true,"file_name":"src/lib.rs","line_start":3}]}}"#).as_deref(),Some("src/lib.rs:3 E0308 型不一致"));
    assert!(diagnostic("未処理の出力").is_none());
}
