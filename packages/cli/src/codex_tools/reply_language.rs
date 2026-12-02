//! Claude Codeの返答を日本語に保つhook。
//! 会話の圧縮後は英語の要約につられて英語で報告しやすいため、圧縮の前後で
//! 条件を残し、それでも英語になった返答だけを一度書き直させる。
//! どの失敗でもセッションを止めない。

use std::io::Read;

use serde_json::{Value, json};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

/// 判定に必要な最小の文字数。短い返答は言語を判定しない。
const MIN_LETTERS: usize = 20;

/// ひらがな/(ひらがな+英字)がこれ未満なら英語の返答とみなす。
/// 日本語の技術的な報告は英語の用語が多くても0.1程度を下回らない。
const MIN_HIRAGANA_RATIO: f64 = 0.05;

const COMPACT_INSTRUCTION: &str = "要約の冒頭に次の作業条件をそのまま記載してください: 「ユーザーへの返答・進捗報告・background作業の完了通知への応答は必ず日本語で書く（思考は英語でもよい）」。";

const COMPACT_CONTEXT: &str = "会話は圧縮され、要約が英語で書かれている場合があります。要約の言語に合わせず、ユーザーへの返答・進捗報告・background作業の完了通知への応答はすべて日本語で書いてください（思考は英語でもかまいません。コード・コマンド・識別子は原文のままにします）。";

const REWRITE_REASON: &str = "直前の返答が日本語ではありません。ユーザーへの返答は日本語で書く規約です。追加の操作はせず、同じ内容を日本語で書き直して返答してください（コード・コマンド・識別子は原文のままにします）。";

pub(crate) fn hook_entrypoint() -> i32 {
    let mut bytes = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes);
    let input = match read {
        Ok(_) if bytes.len() as u64 <= MAX_INPUT_BYTES => {
            serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null)
        }
        _ => Value::Null,
    };
    if let Some(output) = respond(&input) {
        println!("{output}");
    }
    0
}

/// hook入力に対する標準出力。出力しない場合はNone。
fn respond(input: &Value) -> Option<String> {
    match input["hook_event_name"].as_str()? {
        // PreCompactの標準出力は圧縮要約への指示になる。
        "PreCompact" => Some(COMPACT_INSTRUCTION.to_owned()),
        "SessionStart" if input["source"] == "compact" => Some(
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": COMPACT_CONTEXT,
                }
            })
            .to_string(),
        ),
        // 差し戻し後の返答は再判定せず、書き直しの繰り返しを防ぐ。
        "Stop" if input["stop_hook_active"] != true => {
            let message = input["last_assistant_message"].as_str()?;
            is_english(message)
                .then(|| json!({"decision": "block", "reason": REWRITE_REASON}).to_string())
        }
        _ => None,
    }
}

/// コード・URL・パスを除いた本文が主に英語ならtrue。
fn is_english(message: &str) -> bool {
    let prose = strip_code(message);
    let (mut hiragana, mut latin) = (0usize, 0usize);
    for word in prose.split_whitespace() {
        if word.contains("://") || word.contains('/') {
            continue;
        }
        for c in word.chars() {
            match c {
                '\u{3041}'..='\u{309f}' => hiragana += 1,
                'a'..='z' | 'A'..='Z' => latin += 1,
                _ => {}
            }
        }
    }
    latin >= MIN_LETTERS && (hiragana as f64) < MIN_HIRAGANA_RATIO * (hiragana + latin) as f64
}

/// fenced code blockとinline codeを取り除く。
fn strip_code(message: &str) -> String {
    let mut prose = String::new();
    let mut fenced = false;
    for line in message.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        for (index, part) in line.split('`').enumerate() {
            if index % 2 == 0 {
                prose.push_str(part);
                prose.push(' ');
            }
        }
        prose.push('\n');
    }
    prose
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(message: &str, active: bool) -> Value {
        json!({"hook_event_name": "Stop", "stop_hook_active": active, "last_assistant_message": message})
    }

    #[test]
    fn english_reply_is_sent_back_once() {
        let english =
            "The frontend tests pass too. Waiting for the static check before merging the PR.";
        let output: Value = serde_json::from_str(&respond(&stop(english, false)).unwrap()).unwrap();
        assert_eq!(output["decision"], "block");
        assert!(output["reason"].as_str().unwrap().contains("日本語"));
        // 書き直しの後は判定しない。
        assert_eq!(respond(&stop(english, true)), None);
    }

    #[test]
    fn japanese_reply_with_technical_terms_is_accepted() {
        for message in [
            "Lint全種（fmt・diff check・native clippy・wasm clippy 5種）は成功。次にnative unit testを実行します。",
            "Unit test: 607 passed / 0 failed / 2 ignored。回帰smokeの進捗を確認します。",
            "設定を確認しました。\n```rust\nfn main() { println!(\"this is a long english code block\"); }\n```\n`cargo test --workspace --all-features` を実行します。",
            "Done.",
        ] {
            assert_eq!(respond(&stop(message, false)), None, "{message}");
        }
    }

    #[test]
    fn code_paths_and_urls_are_not_counted_as_english() {
        let message = "変更しました。\n```\nlong english output from a build tool that should be ignored entirely\n```\nhttps://example.com/some/long/english/path を参照。";
        assert!(!is_english(message));
    }

    #[test]
    fn compaction_keeps_the_language_condition() {
        let pre = respond(&json!({"hook_event_name": "PreCompact", "trigger": "auto"})).unwrap();
        assert!(pre.contains("日本語"));
        let start: Value = serde_json::from_str(
            &respond(&json!({"hook_event_name": "SessionStart", "source": "compact"})).unwrap(),
        )
        .unwrap();
        assert_eq!(start["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(
            start["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("日本語")
        );
    }

    #[test]
    fn other_events_and_invalid_input_produce_no_output() {
        for input in [
            json!({"hook_event_name": "SessionStart", "source": "startup"}),
            json!({"hook_event_name": "Stop", "stop_hook_active": false}),
            json!({"hook_event_name": "UserPromptSubmit"}),
            Value::Null,
        ] {
            assert_eq!(respond(&input), None);
        }
    }
}
