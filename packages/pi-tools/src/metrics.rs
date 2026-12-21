use super::changes::Changes;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
    time::Instant,
};

struct WriterState {
    writer: BufWriter<File>,
    sequence: u64,
}

/// 自動実行ごとに本文を含まないイベントだけを記録する。
pub(super) struct Metrics {
    writer: Option<Mutex<WriterState>>,
    started: Instant,
}

impl Metrics {
    pub(super) fn new(dir: &Path, enabled: bool) -> Result<Self> {
        let writer = if enabled {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join("metrics.jsonl"))?;
            Some(Mutex::new(WriterState {
                writer: BufWriter::new(file),
                sequence: 0,
            }))
        } else {
            None
        };
        Ok(Self {
            writer,
            started: Instant::now(),
        })
    }

    pub(super) fn message(&self, message: &Value) {
        let usage = &message["usage"];
        self.write(json!({
            "kind": "message",
            "stop_reason": stop_reason(message["stopReason"].as_str()),
            "input_tokens": usage["input"].as_u64(),
            "output_tokens": usage["output"].as_u64(),
            "cache_read_tokens": usage["cacheRead"].as_u64(),
            "cache_write_tokens": usage["cacheWrite"].as_u64(),
            "total_tokens": usage["totalTokens"].as_u64(),
        }));
    }

    pub(super) fn tool(&self, name: Option<&str>, success: bool, changes: Changes) {
        self.write(json!({
            "kind": "tool",
            "tool": tool_name(name),
            "success": success,
            "changed": changes.progress(),
            "source":changes.source, "tests":changes.tests, "docs":changes.docs,
            "other":changes.other, "generated":changes.generated,
        }));
    }

    pub(super) fn event(&self, kind: &'static str) {
        let kind = match kind {
            "request" | "budget" | "tool_start" | "tool_timeout" | "tool_recovery"
            | "cargo_pass" | "cargo_fail" | "acceptance_pass" | "acceptance_fail"
            | "acceptance_timeout" | "timeout" | "recovery" | "retry" | "verified"
            | "unverified" | "stalled" | "incomplete" | "steer" | "cargo" | "acceptance"
            | "unchecked" => kind,
            _ => "unknown",
        };
        self.write(json!({ "kind": "event", "event": kind }));
    }

    fn write(&self, mut record: Value) {
        let Some(writer) = &self.writer else {
            return;
        };
        let Ok(mut state) = writer.lock() else {
            return;
        };
        state.sequence = state.sequence.saturating_add(1);
        record["sequence"] = json!(state.sequence);
        record["elapsed_ms"] =
            json!(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        if serde_json::to_writer(&mut state.writer, &record).is_ok() {
            let _ = state.writer.write_all(b"\n");
            // タイムアウトでも直前の記録を失わないようにする。
            let _ = state.writer.flush();
        }
    }
}

fn stop_reason(value: Option<&str>) -> &'static str {
    match value {
        Some("stop") => "stop",
        Some("toolUse") => "tool_use",
        Some("length") => "length",
        Some("error") => "error",
        Some("aborted") => "aborted",
        Some("pending") => "pending",
        _ => "unknown",
    }
}

fn tool_name(value: Option<&str>) -> &'static str {
    match value {
        Some("read") => "read",
        Some("bash") => "bash",
        Some("edit") => "edit",
        Some("write") => "write",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn records_only_allowlisted_fields_and_flushes_each_event() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let metrics = Metrics::new(dir.path(), true)?;
        metrics.message(&json!({
            "role": "assistant",
            "stopReason": "length",
            "content": [{"text": "private response"}],
            "usage": {"input": 13, "output": 4096, "cacheRead": 9, "cacheWrite": 2, "totalTokens": 4120},
            "file": "/private/project"
        }));
        metrics.tool(
            Some("bash"),
            true,
            Changes {
                source: true,
                ..Default::default()
            },
        );
        metrics.tool(
            Some("private-command"),
            false,
            Changes {
                generated: true,
                ..Default::default()
            },
        );
        metrics.event("retry");
        metrics.event("private-event");

        let path = dir.path().join("metrics.jsonl");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        let content = fs::read_to_string(path)?;
        assert!(!content.contains("private response"));
        assert!(!content.contains("/private/project"));
        assert!(!content.contains("private-command"));
        assert!(!content.contains("private-event"));

        let records = content
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(records.len(), 5);
        assert_eq!(records[0]["sequence"], 1);
        assert_eq!(records[0]["stop_reason"], "length");
        assert_eq!(records[0]["input_tokens"], 13);
        assert_eq!(records[0]["output_tokens"], 4096);
        assert_eq!(records[0]["cache_read_tokens"], 9);
        assert_eq!(records[0]["cache_write_tokens"], 2);
        assert_eq!(records[0]["total_tokens"], 4120);
        assert_eq!(records[1]["tool"], "bash");
        assert_eq!(records[1]["success"], true);
        assert_eq!(records[1]["changed"], true);
        assert_eq!(records[2]["tool"], "unknown");
        assert_eq!(records[2]["generated"], true);
        assert_eq!(records[2]["changed"], false);
        assert_eq!(records[3]["event"], "retry");
        assert_eq!(records[4]["event"], "unknown");
        assert!(records.iter().all(|record| record["elapsed_ms"].is_u64()));
        Ok(())
    }

    #[test]
    fn missing_values_are_null_and_disabled_mode_creates_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let metrics = Metrics::new(dir.path(), true)?;
        metrics.message(&json!({"stopReason":"custom", "usage":{"input":"unknown"}}));
        metrics.tool(
            None,
            false,
            Changes {
                generated: true,
                ..Default::default()
            },
        );
        let records = fs::read_to_string(dir.path().join("metrics.jsonl"))?;
        let records = records
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(records[0]["stop_reason"], "unknown");
        assert!(records[0]["input_tokens"].is_null());
        assert!(records[0]["output_tokens"].is_null());
        assert_eq!(records[1]["tool"], "unknown");

        let disabled = tempfile::tempdir()?;
        let metrics = Metrics::new(disabled.path(), false)?;
        metrics.event("timeout");
        assert!(!disabled.path().join("metrics.jsonl").exists());
        Ok(())
    }

    #[test]
    fn refuses_to_overwrite_existing_metrics() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("metrics.jsonl");
        fs::write(&path, "existing\n")?;
        assert!(Metrics::new(dir.path(), true).is_err());
        assert_eq!(fs::read_to_string(path)?, "existing\n");
        Ok(())
    }
}
