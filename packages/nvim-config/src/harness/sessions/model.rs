//! Sessions欄とwinbarのデータ型、各エージェントの保存ファイルの解析、表示ロジック。
//! 保存形式は各ツールの非公開の内部仕様なので、読めない値は無視して異常終了させない。
//! Neovim APIに依存しないためunit testで検証する。

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::harness::ci::model::format_duration;

/// 終了したセッションを表示する期間（秒）。
pub const RECENT_SECONDS: i64 = 24 * 60 * 60;

/// 一度に表示する件数。「さらに読み込む」でこの件数ずつ増やす。
pub const PAGE_SIZE: usize = 10;

/// 一覧の末尾に出す、表示件数を切り替える行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paging {
    /// 次の`PAGE_SIZE`件を足す。
    More,
    /// 最新の`PAGE_SIZE`件だけに戻す。
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Agy,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Agy => "agy",
        }
    }

    /// プロセス名からエージェントを特定する。
    pub fn from_process(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Agent::Claude),
            "codex" => Some(Agent::Codex),
            "agy" => Some(Agent::Agy),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// 応答を生成中・作業中。
    Working,
    /// 入力待ち。
    Idle,
    /// 最後の依頼が完了した。
    Done,
    /// 最後の依頼が中断された。
    Aborted,
    /// プロセスが終了している。
    Ended,
    /// Antigravityの最終入力（状態は分からない）。
    LastInput,
    /// その他の値。
    Other(String),
}

impl Activity {
    fn label(&self) -> &str {
        match self {
            Activity::Working => "作業中",
            Activity::Idle => "待機中",
            Activity::Done => "完了",
            Activity::Aborted => "中断",
            Activity::Ended => "終了",
            Activity::LastInput => "最終入力",
            Activity::Other(text) => text,
        }
    }
}

/// 起動中のエージェントのプロセス。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub agent: Agent,
    pub pid: u32,
    pub ppid: u32,
    pub cwd: PathBuf,
}

/// 一覧の1行。
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub agent: Agent,
    pub cwd: PathBuf,
    pub id: Option<String>,
    pub name: Option<String>,
    /// 最終更新（UNIX秒）。
    pub updated: i64,
    pub activity: Activity,
    /// 起動中ならそのプロセス。
    pub process: Option<Process>,
    /// プロセスとの対応がcwdと更新時刻からの推定か。
    pub estimated: bool,
}

impl Row {
    pub fn is_live(&self) -> bool {
        self.process.is_some()
    }

    /// 再開に使うコマンド。Antigravityは会話IDが分からないため再開できない。
    pub fn resume_command(&self) -> Option<Vec<String>> {
        let id = self.id.clone()?;
        match self.agent {
            Agent::Claude => Some(vec!["claude".into(), "--resume".into(), id]),
            Agent::Codex => Some(vec!["codex".into(), "resume".into(), id]),
            Agent::Agy => None,
        }
    }

    /// Neovimのterminal jobのpidと対応するか。`:terminal`はshell経由で起動することがあるため親も見る。
    pub fn matches_job(&self, job_pid: u32) -> bool {
        self.process
            .as_ref()
            .is_some_and(|p| p.pid == job_pid || p.ppid == job_pid)
    }
}

/// `~/.claude/sessions/<pid>.json`。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSession {
    pub pid: u32,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

pub fn claude_activity(status: Option<&str>) -> Activity {
    match status {
        Some("busy") => Activity::Working,
        Some("idle") => Activity::Idle,
        Some(other) => Activity::Other(other.to_string()),
        None => Activity::Other("不明".to_string()),
    }
}

/// Claude Codeがプロジェクトの保存先に使うディレクトリ名（英数字以外を`-`にする）。
pub fn claude_project_dir(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// JSONLの各行から最初に見つかった`cwd`を返す。
pub fn first_cwd(text: &str) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Line {
        cwd: Option<PathBuf>,
    }
    text.lines()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .find_map(|line| line.cwd)
}

/// Codexのrolloutファイルの先頭行（`session_meta`）。
#[derive(Debug, PartialEq)]
pub struct CodexMeta {
    pub id: String,
    pub cwd: PathBuf,
}

pub fn parse_codex_meta(first_line: &str) -> Option<CodexMeta> {
    #[derive(Deserialize)]
    struct Line {
        #[serde(rename = "type")]
        kind: String,
        payload: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        id: String,
        cwd: PathBuf,
    }
    let line: Line = serde_json::from_str(first_line).ok()?;
    (line.kind == "session_meta").then_some(CodexMeta {
        id: line.payload.id,
        cwd: line.payload.cwd,
    })
}

/// Codexのrolloutファイル末尾から、最後の依頼の状態を返す。
pub fn codex_activity(tail: &str) -> Activity {
    #[derive(Deserialize)]
    struct Line {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        payload: Option<Payload>,
    }
    #[derive(Deserialize)]
    struct Payload {
        #[serde(rename = "type", default)]
        kind: Option<String>,
    }
    for line in tail.lines().rev() {
        let Ok(line) = serde_json::from_str::<Line>(line) else {
            // 末尾を途中から読むため、先頭の行は壊れていることがある。
            continue;
        };
        if line.kind != "event_msg" {
            continue;
        }
        match line.payload.and_then(|p| p.kind).as_deref() {
            Some("task_started") => return Activity::Working,
            Some("task_complete") => return Activity::Done,
            Some("turn_aborted") => return Activity::Aborted,
            _ => {}
        }
    }
    Activity::Other("不明".to_string())
}

/// Antigravityの`history.jsonl`から、workspaceごとの最終入力時刻（UNIX秒）を返す。
pub fn agy_last_inputs(text: &str) -> Vec<(PathBuf, i64)> {
    #[derive(Deserialize)]
    struct Line {
        workspace: Option<PathBuf>,
        timestamp: Option<i64>,
    }
    let mut latest: Vec<(PathBuf, i64)> = Vec::new();
    for line in text.lines() {
        let Ok(Line {
            workspace: Some(ws),
            timestamp: Some(ts),
        }) = serde_json::from_str::<Line>(line)
        else {
            continue;
        };
        let ts = ts / 1000;
        match latest.iter_mut().find(|(p, _)| *p == ws) {
            Some(entry) if entry.1 < ts => entry.1 = ts,
            Some(_) => {}
            None => latest.push((ws, ts)),
        }
    }
    latest
}

/// `paths`のどれかの配下にあるか。`paths`が空なら常に真。
pub fn within(path: &Path, paths: &[PathBuf]) -> bool {
    paths.is_empty() || paths.iter().any(|p| path.starts_with(p))
}

/// 起動中を先に、残りを新しい順に並べ、古い終了済みを除く。件数の上限は表示側で扱う。
pub fn arrange(mut rows: Vec<Row>, now: i64) -> Vec<Row> {
    rows.retain(|r| r.is_live() || now - r.updated <= RECENT_SECONDS);
    rows.sort_by(|a, b| {
        b.is_live()
            .cmp(&a.is_live())
            .then(b.updated.cmp(&a.updated))
    });
    rows
}

/// `total`件のうち`limit`件まで表示するときの末尾の行。
pub fn paging_lines(total: usize, limit: usize) -> Vec<(String, Paging)> {
    let shown = total.min(limit);
    let mut lines = Vec::new();
    if shown < total {
        lines.push((
            format!("  ▸ さらに読み込む（{total}件中{shown}件を表示中）"),
            Paging::More,
        ));
    }
    if limit > PAGE_SIZE && total > PAGE_SIZE {
        lines.push((format!("  ▴ 最新{PAGE_SIZE}件のみにする"), Paging::Latest));
    }
    lines
}

/// `$HOME`を`~`に置き換えて表示する。
pub fn display_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn icon(row: &Row) -> &'static str {
    if row.is_live() {
        "●"
    } else if row.activity == Activity::Done {
        "✓"
    } else {
        "○"
    }
}

/// Sessions欄の1行の表示。`buf`はNeovim内のterminal bufferの番号。
pub fn row_text(row: &Row, buf: Option<i32>, now: i64, home: Option<&Path>) -> String {
    let mut text = format!(
        "  {} {:<6}  {}  {}  {}前",
        icon(row),
        row.agent.name(),
        row.activity.label(),
        display_path(&row.cwd, home),
        format_duration(now - row.updated)
    );
    if row.estimated {
        text.push_str("  (推定)");
    }
    if let Some(buf) = buf {
        text.push_str(&format!("  buf {buf}"));
    } else if row.is_live() {
        text.push_str("  Neovim外");
    }
    if let Some(name) = row.name.as_deref().filter(|n| !n.is_empty()) {
        text.push_str(&format!("  「{name}」"));
    }
    text
}

/// winbarの表示。値に含まれる`%`はエスケープし、狭いwindowではエージェント名と状態を残して
/// 後ろ（ディレクトリとセッション名）から省略されるよう`%<`を置く。
pub fn winbar_text(agent: &str, row: Option<&Row>, home: Option<&Path>) -> String {
    let Some(row) = row else {
        return format!(" {}", agent.replace('%', "%%"));
    };
    let head = format!(" {agent} · {}", row.activity.label());
    let mut tail = format!(" · {}", display_path(&row.cwd, home));
    if let Some(name) = row.name.as_deref().filter(|n| !n.is_empty()) {
        tail.push_str(&format!(" · {name}"));
    }
    format!("{}%<{}", head.replace('%', "%%"), tail.replace('%', "%%"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(agent: Agent, updated: i64, live: bool) -> Row {
        Row {
            agent,
            cwd: PathBuf::from("/home/user/repo"),
            id: Some("id-1".to_string()),
            name: None,
            updated,
            activity: Activity::Idle,
            process: live.then(|| Process {
                agent,
                pid: 100,
                ppid: 99,
                cwd: PathBuf::from("/home/user/repo"),
            }),
            estimated: false,
        }
    }

    #[test]
    fn claude_session_json_is_parsed_and_mapped() {
        let json = r#"{"pid":42,"cwd":"/work/a","sessionId":"s1","name":"demo","status":"busy","updatedAt":1700000000123,"extra":true}"#;
        let session: ClaudeSession = serde_json::from_str(json).unwrap();
        assert_eq!(session.pid, 42);
        assert_eq!(session.updated_at, Some(1_700_000_000_123));
        assert_eq!(
            claude_activity(session.status.as_deref()),
            Activity::Working
        );
        assert_eq!(claude_activity(Some("idle")), Activity::Idle);
        assert_eq!(
            claude_activity(Some("waiting")),
            Activity::Other("waiting".to_string())
        );
    }

    #[test]
    fn claude_project_dir_replaces_non_alphanumerics() {
        assert_eq!(
            claude_project_dir(Path::new("/home/user/my.repo_x")),
            "-home-user-my-repo-x"
        );
    }

    #[test]
    fn first_cwd_skips_lines_without_cwd() {
        let text = "{\"type\":\"meta\"}\nnot json\n{\"cwd\":\"/work/b\",\"type\":\"user\"}\n";
        assert_eq!(first_cwd(text), Some(PathBuf::from("/work/b")));
        assert_eq!(first_cwd("{}"), None);
    }

    #[test]
    fn codex_meta_and_activity_are_parsed() {
        let meta = r#"{"type":"session_meta","payload":{"id":"c1","cwd":"/work/c","other":1}}"#;
        assert_eq!(
            parse_codex_meta(meta),
            Some(CodexMeta {
                id: "c1".to_string(),
                cwd: PathBuf::from("/work/c"),
            })
        );
        assert_eq!(
            parse_codex_meta(r#"{"type":"event_msg","payload":{}}"#),
            None
        );

        let tail = "broken line from the middle\n\
                    {\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n\
                    {\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n\
                    {\"type\":\"response_item\",\"payload\":{\"type\":\"message\"}}\n";
        assert_eq!(codex_activity(tail), Activity::Done);
        let working = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}";
        assert_eq!(codex_activity(working), Activity::Working);
        assert_eq!(
            codex_activity("{\"type\":\"event_msg\",\"payload\":{\"type\":\"turn_aborted\"}}"),
            Activity::Aborted
        );
    }

    #[test]
    fn agy_history_keeps_latest_per_workspace() {
        let text = "{\"workspace\":\"/w/a\",\"timestamp\":1000000}\n\
                    {\"workspace\":\"/w/b\",\"timestamp\":5000000}\n\
                    {\"workspace\":\"/w/a\",\"timestamp\":3000000}\n\
                    {\"broken\":true}\n";
        let latest = agy_last_inputs(text);
        assert_eq!(
            latest,
            vec![(PathBuf::from("/w/a"), 3000), (PathBuf::from("/w/b"), 5000)]
        );
    }

    #[test]
    fn within_matches_repo_and_worktree_paths() {
        let paths = [PathBuf::from("/w/repo"), PathBuf::from("/w/repo-feat")];
        assert!(within(Path::new("/w/repo/sub"), &paths));
        assert!(within(Path::new("/w/repo-feat"), &paths));
        assert!(!within(Path::new("/w/other"), &paths));
        assert!(within(Path::new("/anything"), &[]));
    }

    #[test]
    fn arrange_puts_live_first_and_drops_old_ended() {
        let now = 100_000;
        let rows = vec![
            row(Agent::Codex, now - 10, false),
            row(Agent::Claude, now - 500, true),
            row(Agent::Agy, now - RECENT_SECONDS - 1, false),
            row(Agent::Claude, now - 60, false),
        ];
        let arranged = arrange(rows, now);
        let order: Vec<(Agent, i64)> = arranged
            .iter()
            .map(|r| (r.agent, now - r.updated))
            .collect();
        assert_eq!(
            order,
            vec![
                (Agent::Claude, 500),
                (Agent::Codex, 10),
                (Agent::Claude, 60)
            ]
        );
    }

    #[test]
    fn arrange_keeps_every_recent_row() {
        let now = 100_000;
        let rows = (0..25).map(|i| row(Agent::Codex, now - i, false)).collect();
        assert_eq!(arrange(rows, now).len(), 25);
    }

    #[test]
    fn paging_lines_offer_more_and_latest() {
        assert!(paging_lines(10, PAGE_SIZE).is_empty());
        assert_eq!(
            paging_lines(23, PAGE_SIZE),
            vec![(
                "  ▸ さらに読み込む（23件中10件を表示中）".to_string(),
                Paging::More
            )]
        );
        assert_eq!(
            paging_lines(23, 20),
            vec![
                (
                    "  ▸ さらに読み込む（23件中20件を表示中）".to_string(),
                    Paging::More
                ),
                ("  ▴ 最新10件のみにする".to_string(), Paging::Latest),
            ]
        );
        assert_eq!(
            paging_lines(23, 30),
            vec![("  ▴ 最新10件のみにする".to_string(), Paging::Latest)]
        );
        // 件数が減って全件が収まるなら、戻す行も出さない。
        assert!(paging_lines(8, 20).is_empty());
    }

    #[test]
    fn row_text_and_winbar_show_state_location_and_buffer() {
        let mut live = row(Agent::Claude, 88, true);
        live.activity = Activity::Working;
        live.name = Some("harness 100%".to_string());
        let home = Some(Path::new("/home/user"));
        assert_eq!(
            row_text(&live, Some(3), 100, home),
            "  ● claude  作業中  ~/repo  12秒前  buf 3  「harness 100%」"
        );
        assert_eq!(
            row_text(&live, None, 100, home),
            "  ● claude  作業中  ~/repo  12秒前  Neovim外  「harness 100%」"
        );
        let mut done = row(Agent::Codex, 0, false);
        done.activity = Activity::Done;
        done.estimated = true;
        assert_eq!(
            row_text(&done, None, 60, home),
            "  ✓ codex   完了  ~/repo  1分00秒前  (推定)"
        );
        assert_eq!(
            winbar_text("claude", Some(&live), home),
            " claude · 作業中%< · ~/repo · harness 100%%"
        );
        assert_eq!(winbar_text("agy", None, home), " agy");
    }

    #[test]
    fn resume_command_and_job_matching() {
        let claude = row(Agent::Claude, 0, true);
        assert_eq!(
            claude.resume_command(),
            Some(vec!["claude".into(), "--resume".into(), "id-1".into()])
        );
        assert_eq!(
            row(Agent::Codex, 0, false).resume_command(),
            Some(vec!["codex".into(), "resume".into(), "id-1".into()])
        );
        assert_eq!(row(Agent::Agy, 0, false).resume_command(), None);
        assert!(claude.matches_job(100));
        assert!(claude.matches_job(99));
        assert!(!claude.matches_job(1));
    }
}
