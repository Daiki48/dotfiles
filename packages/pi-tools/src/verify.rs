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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TestSummary {
    suites: usize,
    passed: u64,
    failed: u64,
    ignored: u64,
}

impl TestSummary {
    fn parse(line: &str) -> Option<Self> {
        let result = line.trim().strip_prefix("test result: ")?;
        let passed = count_before(result, " passed;")?;
        let failed = count_before(result, " failed;")?;
        let ignored = count_before(result, " ignored;")?;
        Some(Self {
            suites: 1,
            passed,
            failed,
            ignored,
        })
    }

    fn include(&mut self, other: Self) {
        self.suites += other.suites;
        self.passed = self.passed.saturating_add(other.passed);
        self.failed = self.failed.saturating_add(other.failed);
        self.ignored = self.ignored.saturating_add(other.ignored);
    }

    fn confirms_passed_tests(self) -> bool {
        self.suites > 0 && self.passed > 0 && self.failed == 0
    }
}

fn count_before(result: &str, suffix: &str) -> Option<u64> {
    result
        .split_once(suffix)?
        .0
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

pub(super) fn check() -> Result<()> {
    check_with_required_tests(false)
}

pub(super) fn check_required() -> Result<()> {
    check_with_required_tests(true)
}

fn check_with_required_tests(require_passed_tests: bool) -> Result<()> {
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
        let mut tests = TestSummary::default();
        let mut test_failures = Vec::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line?;
            if args[0] == "test"
                && let Some(summary) = TestSummary::parse(&line)
            {
                if summary.failed > 0 && test_failures.len() < 8 {
                    test_failures.push(line.chars().take(300).collect::<String>());
                }
                tests.include(summary);
                continue;
            }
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
            } else if args[0] == "test"
                && test_failures.len() < 8
                && ["FAILED", "panicked at", "failures:"]
                    .iter()
                    .any(|part| line.contains(part))
            {
                test_failures.push(line.chars().take(300).collect());
            } else if args[0] == "fmt" {
                println!("{}", line.chars().take(300).collect::<String>());
            }
        }
        let status = child.wait()?;
        let diagnostics = errors.into_iter().take(8).collect::<Vec<_>>().join("; ");
        if !diagnostics.is_empty() {
            println!("{diagnostics}");
        }
        for detail in &test_failures {
            println!("テスト失敗 {detail}");
        }
        ensure!(
            status.success() && (args[0] == "fmt" || (artifact && finished)),
            "cargo {} の検査失敗。診断: {}",
            args[0],
            diagnostics
        );
        if args[0] == "test" {
            if require_passed_tests {
                ensure!(
                    tests.confirms_passed_tests(),
                    "cargo test は終了しましたが、合格テストを確認できません（suite {}、合格 {}、失敗 {}、無視 {}）",
                    tests.suites,
                    tests.passed,
                    tests.failed,
                    tests.ignored
                );
            }
            if tests.suites == 0 {
                println!("cargo test 成功（テスト結果未確認）");
            } else if tests.passed == 0 {
                println!(
                    "cargo test 成功（合格テストなし。{} suite、{} 件無視）",
                    tests.suites, tests.ignored
                );
            } else {
                println!(
                    "cargo test 成功（{} suite、{} 件合格、{} 件無視）",
                    tests.suites, tests.passed, tests.ignored
                );
            }
        } else {
            println!("cargo {} 成功", args[0]);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn limits_diagnostics() {
    assert_eq!(diagnostic(r#"{"message":{"level":"error","code":{"code":"E0308"},"message":"型不一致","spans":[{"is_primary":true,"file_name":"src/lib.rs","line_start":3}]}}"#).as_deref(),Some("src/lib.rs:3 E0308 型不一致"));
    assert!(diagnostic("未処理の出力").is_none());
}

#[cfg(test)]
#[test]
fn test_summaries_count_passes_and_ignore_empty_suites() {
    assert_eq!(
        TestSummary::parse(
            "test result: ok. 7 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        ),
        Some(TestSummary {
            suites: 1,
            passed: 7,
            failed: 0,
            ignored: 2,
        })
    );
    assert_eq!(
        TestSummary::parse(
            "test result: ok. 0 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        ),
        Some(TestSummary {
            suites: 1,
            passed: 0,
            failed: 0,
            ignored: 3,
        })
    );
    assert_eq!(
        TestSummary::parse(
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        ),
        Some(TestSummary {
            suites: 1,
            passed: 0,
            failed: 0,
            ignored: 0,
        })
    );
    assert_eq!(TestSummary::parse("test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s").unwrap().failed, 1);
    assert_eq!(TestSummary::parse("cargo test succeeded"), None);
}

#[cfg(test)]
#[test]
fn required_check_needs_a_passed_test() {
    assert!(
        TestSummary {
            suites: 2,
            passed: 1,
            failed: 0,
            ignored: 3,
        }
        .confirms_passed_tests()
    );
    for summary in [
        TestSummary::default(),
        TestSummary {
            suites: 1,
            passed: 0,
            failed: 0,
            ignored: 3,
        },
        TestSummary {
            suites: 1,
            passed: 1,
            failed: 1,
            ignored: 0,
        },
    ] {
        assert!(!summary.confirms_passed_tests());
    }
}
