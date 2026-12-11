//! CI欄のデータ型と表示ロジック。Neovim APIに依存しないためunit testで検証する。

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

/// `actions/runs`の応答。
#[derive(Debug, Clone, Deserialize)]
pub struct RunsResponse {
    pub workflow_runs: Vec<Run>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Run {
    pub id: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_title: String,
    #[serde(default)]
    pub head_branch: Option<String>,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub run_started_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub run_number: u64,
    /// `push`や`pull_request`など、runを起動したevent。
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub actor: Option<Actor>,
    /// runが動いたcommit。関連するPR・Issueを探すのに使う。
    #[serde(default)]
    pub head_sha: String,
    /// タグのpushで起動したrun。APIの応答には無いため、手元のタグと照合して付ける。
    #[serde(skip)]
    pub tag: bool,
}

impl Run {
    /// Event列の表示。タグのpushは、branchへのpushと見分けられるようにする。
    pub fn event_label(&self) -> &str {
        match self.event.as_str() {
            "" => "-",
            "push" if self.tag => "push (tag)",
            event => event,
        }
    }
}

/// タグのpushで起動したrunに印を付ける。タグのpushでは`head_branch`にタグ名が入る。
pub fn mark_tags(runs: &mut [Run], tags: &HashSet<String>) {
    for run in runs {
        run.tag = run.event == "push"
            && run
                .head_branch
                .as_ref()
                .is_some_and(|name| tags.contains(name));
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Actor {
    pub login: String,
}

/// `actions/runs/{id}/jobs`の応答。
#[derive(Debug, Clone, Deserialize)]
pub struct JobsResponse {
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Step {
    pub number: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
}

/// run・job・stepに共通する表示用の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Success,
    Failure,
    Cancelled,
    Skipped,
}

impl State {
    pub fn from_api(status: &str, conclusion: Option<&str>) -> Self {
        match status {
            "completed" => match conclusion {
                Some("success") => State::Success,
                Some("cancelled") => State::Cancelled,
                Some("skipped" | "neutral") => State::Skipped,
                _ => State::Failure,
            },
            "in_progress" => State::Running,
            _ => State::Queued,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, State::Queued | State::Running)
    }

    fn icon(self) -> &'static str {
        match self {
            State::Queued => "◌",
            State::Running => "●",
            State::Success => "✓",
            State::Failure => "✗",
            State::Cancelled => "⊘",
            State::Skipped => "-",
        }
    }

    fn label(self) -> &'static str {
        match self {
            State::Queued => "保留",
            State::Running => "実行中",
            State::Success => "成功",
            State::Failure => "失敗",
            State::Cancelled => "キャンセル",
            State::Skipped => "スキップ",
        }
    }
}

impl Run {
    pub fn state(&self) -> State {
        State::from_api(&self.status, self.conclusion.as_deref())
    }

    /// 取得済みのjobも踏まえた状態。一覧とjobは別々に取得するため、一覧では保留のままでも
    /// jobが既に動いていることがある。その場合はjobに合わせて実行中とする。
    pub fn state_with_jobs(&self, jobs: Option<&Fetch<Vec<Job>>>) -> State {
        let state = self.state();
        match jobs {
            Some(Fetch::Loaded(jobs))
                if state == State::Queued && jobs.iter().any(|j| j.state() == State::Running) =>
            {
                State::Running
            }
            _ => state,
        }
    }
}

impl Job {
    pub fn state(&self) -> State {
        State::from_api(&self.status, self.conclusion.as_deref())
    }
}

impl Step {
    pub fn state(&self) -> State {
        State::from_api(&self.status, self.conclusion.as_deref())
    }
}

/// 一覧に出すrunの範囲。`m`で順に切り替える。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// branchを問わず、リポジトリ全体の直近のrun。
    #[default]
    All,
    /// 今のbranchのrun。
    Current,
    /// mainのrun。
    Main,
}

impl Target {
    pub fn next(self) -> Self {
        match self {
            Target::All => Target::Current,
            Target::Current => Target::Main,
            Target::Main => Target::All,
        }
    }

    /// 見出しに出す対象と、`m`の切替先。`branch`は今のbranch名。
    pub fn label(self, branch: &str) -> String {
        match self {
            Target::All => "全branch（m で今のbranchだけ）".to_string(),
            Target::Current => format!("今のbranch {branch} だけ（m でmainだけ）"),
            Target::Main => "mainだけ（m で全branch）".to_string(),
        }
    }
}

/// 前回の更新から`interval`秒以上経っていれば取り直す。実行中のrunが無くても
/// 取り直すことで、表示後に始まったrunを拾う。
pub fn poll_due(updated_at: Option<i64>, now: i64, interval: i64) -> bool {
    updated_at.is_some_and(|t| now - t >= interval)
}

/// ツリーの開閉単位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Node {
    Run(u64),
    Job(u64),
    Step {
        job: u64,
        number: u64,
    },
    /// 一覧の末尾の「さらに読み込む」。開かずに次の古いrunを取りに行く。
    More,
    /// 一覧の末尾の「最新N件に戻す」。読み足した古いrunを捨てる。
    Less,
}

/// 一覧の末尾から古いrunを足す操作の状態。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum More {
    #[default]
    Available,
    Loading,
    Failed(String),
    /// これ以上古いrunは無い。
    Exhausted,
}

/// 最新の一覧の後ろに、読み足した古いrunを並べる。最新の一覧が新しいrunで押し下げられると
/// 読み足した分と重なるため、重複したrunは最新の一覧の方だけ残す。
pub fn merge_runs<'a>(latest: &'a [Run], older: &'a [Run]) -> Vec<&'a Run> {
    let mut seen = HashSet::new();
    latest
        .iter()
        .chain(older)
        .filter(|r| seen.insert(r.id))
        .collect()
}

/// 非同期に取得する値の状態。
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch<T> {
    Loading,
    Loaded(T),
    Failed(String),
}

/// stepごとに分けたjobのログ。`offsets`は全文中で各stepが始まる行番号（0始まり）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JobLog {
    pub lines: Vec<String>,
    pub steps: HashMap<u64, Vec<String>>,
    pub offsets: HashMap<u64, usize>,
}

/// 描画した行に対応するツリー上の位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiLine {
    /// 開閉できるnode。ログ行やメッセージ行では`None`。
    pub node: Option<Node>,
    /// `h`で畳む親node。
    pub parent: Option<Node>,
    /// `o`で全文を開くjob。
    pub job: Option<u64>,
    /// `o`で移動するstep。
    pub step: Option<u64>,
    /// 関連するPR・Issueの行。値はrunのid。Enterでカーソル下の番号を開く。
    pub links: Option<u64>,
}

/// runに関連するPRと、PRが閉じるIssue。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Links {
    pub prs: Vec<u64>,
    pub issues: Vec<u64>,
}

/// 関連の行から開く先。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Pr(u64),
    Issue(u64),
}

/// commitに関連するPRと、PRが閉じるIssueを1回で取るGraphQLのquery。
/// 別のリポジトリのPR・Issueは番号だけでは開けないため、リポジトリのidで除く。
pub const LINKS_QUERY: &str = "query($owner: String!, $name: String!, $sha: GitObjectID!) {
  repository(owner: $owner, name: $name) {
    id
    object(oid: $sha) {
      ... on Commit {
        associatedPullRequests(first: 5) {
          nodes { number repository { id }
            closingIssuesReferences(first: 10) { nodes { number repository { id } } } }
        }
      }
    }
  }
}";

#[derive(Debug, Deserialize)]
pub struct LinksResponse {
    data: LinksData,
}

#[derive(Debug, Deserialize)]
struct LinksData {
    repository: Option<LinksRepository>,
}

#[derive(Debug, Deserialize)]
struct LinksRepository {
    id: String,
    object: Option<LinksCommit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinksCommit {
    #[serde(default)]
    associated_pull_requests: Option<Nodes<LinkedPr>>,
}

#[derive(Debug, Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkedPr {
    number: u64,
    repository: RepositoryId,
    closing_issues_references: Option<Nodes<LinkedIssue>>,
}

#[derive(Debug, Deserialize)]
struct LinkedIssue {
    number: u64,
    repository: RepositoryId,
}

#[derive(Debug, Deserialize)]
struct RepositoryId {
    id: String,
}

impl LinksResponse {
    /// 同じリポジトリのPRとIssueを、重複を除いて現れた順に返す。
    pub fn links(self) -> Links {
        let mut links = Links::default();
        let Some(repo) = self.data.repository else {
            return links;
        };
        let prs = repo
            .object
            .and_then(|c| c.associated_pull_requests)
            .map(|n| n.nodes)
            .unwrap_or_default();
        for pr in prs.into_iter().filter(|pr| pr.repository.id == repo.id) {
            if !links.prs.contains(&pr.number) {
                links.prs.push(pr.number);
            }
            let issues = pr.closing_issues_references.map(|n| n.nodes);
            for issue in issues.unwrap_or_default() {
                if issue.repository.id == repo.id && !links.issues.contains(&issue.number) {
                    links.issues.push(issue.number);
                }
            }
        }
        links
    }
}

/// 関連の行の文字列と、各番号が占めるbyte範囲。
pub fn link_line(links: &Links) -> (String, Vec<(std::ops::Range<usize>, Link)>) {
    let mut text = "  ↳".to_string();
    let mut spans = Vec::new();
    let groups = [
        ("PR", &links.prs, Link::Pr as fn(u64) -> Link),
        ("Issue", &links.issues, Link::Issue as fn(u64) -> Link),
    ];
    for (label, numbers, link) in &groups {
        if numbers.is_empty() {
            continue;
        }
        text.push_str(if spans.is_empty() { " " } else { "  " });
        text.push_str(label);
        for number in numbers.iter() {
            text.push(' ');
            let start = text.len();
            text.push_str(&format!("#{number}"));
            spans.push((start..text.len(), link(*number)));
        }
    }
    (text, spans)
}

/// 関連の行で、カーソルのbyte位置`col`が指す先。番号の外ならPRを優先して最初の1件。
pub fn link_at(links: &Links, col: usize) -> Option<Link> {
    let (_, spans) = link_line(links);
    spans
        .iter()
        .find(|(range, _)| range.contains(&col))
        .or_else(|| spans.first())
        .map(|(_, link)| *link)
}

/// stepのログとしてツリー内に表示する最大行数。
pub const LOG_TAIL: usize = 40;

/// 描画に必要な状態をまとめたもの。
pub struct View<'a> {
    pub branch: &'a str,
    pub runs: Option<&'a Fetch<Vec<Run>>>,
    /// 「さらに読み込む」で足した古いrun。
    pub older: &'a [Run],
    pub more: &'a More,
    pub jobs: &'a HashMap<u64, Fetch<Vec<Job>>>,
    /// 関連のPR・Issue。取得中・失敗・関連なしのrunでは行を出さず、CI欄を静かに保つ。
    pub links: &'a HashMap<u64, Fetch<Links>>,
    pub logs: &'a HashMap<u64, Fetch<JobLog>>,
    pub expanded: &'a HashSet<Node>,
    pub now: i64,
    pub rate: Option<(u64, u64)>,
    pub updated_at: Option<i64>,
}

/// `2026-01-02T03:04:05Z`や小数秒付きの時刻をUNIX秒へ変換する。
pub fn parse_timestamp(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnantのdays_from_civil。
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// 経過秒を`3分12秒`のように表す。
pub fn format_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (hours, minutes, secs) = (seconds / 3_600, seconds % 3_600 / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}時間{minutes:02}分")
    } else if minutes > 0 {
        format!("{minutes}分{secs:02}秒")
    } else {
        format!("{secs}秒")
    }
}

fn elapsed(started: Option<&str>, completed: Option<&str>, now: i64) -> Option<String> {
    let start = parse_timestamp(started?)?;
    let end = completed.and_then(parse_timestamp).unwrap_or(now);
    Some(format_duration(end - start))
}

/// runが実際に動いた時間。最初のjobが始まってから最後のjobが終わるまでで、runnerを待つ
/// 保留の時間は含めない。jobが未取得なら`…`、どのjobも始まっていなければ`-`とする。
fn run_duration(state: State, jobs: Option<&Fetch<Vec<Job>>>, now: i64) -> String {
    let jobs = match jobs {
        None | Some(Fetch::Loading) => return "…".to_string(),
        Some(Fetch::Failed(_)) => return "-".to_string(),
        Some(Fetch::Loaded(jobs)) => jobs,
    };
    // 保留のjobとスキップしたjobは動いていないため数えない。
    let ran = || {
        jobs.iter()
            .filter(|j| !matches!(j.state(), State::Queued | State::Skipped))
    };
    let Some(start) = ran()
        .filter_map(|j| j.started_at.as_deref().and_then(parse_timestamp))
        .min()
    else {
        return "-".to_string();
    };
    let end = if state.is_active() {
        now
    } else {
        ran()
            .filter_map(|j| j.completed_at.as_deref().and_then(parse_timestamp))
            .max()
            .unwrap_or(start)
    };
    format_duration(end - start)
}

/// 端末上の表示幅。日本語などの全角文字を2、それ以外を1と数える。
fn char_width(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

pub fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 表示幅が`max`を超える場合、末尾を`…`にして`max`以内に収める。
pub fn truncate(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_string();
    }
    let mut head = String::new();
    let mut width = 0;
    for c in text.chars() {
        let w = char_width(c);
        if width + w + 1 > max {
            break;
        }
        head.push(c);
        width += w;
    }
    head.push('…');
    head
}

/// 表示幅が`width`になるよう右を空白で埋める。
pub fn pad(text: &str, width: usize) -> String {
    let fill = width.saturating_sub(display_width(text));
    format!("{text}{}", " ".repeat(fill))
}

/// 端末の色付けなどのエスケープシーケンスを取り除く。
pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' && c != '\u{feff}' {
            out.push(c);
        }
    }
    out
}

/// 行頭の`2026-01-02T03:04:05.1234567Z `を時刻と本文に分ける。
fn split_timestamp(line: &str) -> (Option<i64>, &str) {
    match line.split_once(' ') {
        Some((head, rest)) if head.ends_with('Z') => match parse_timestamp(head) {
            Some(ts) => (Some(ts), rest),
            None => (None, line),
        },
        _ => (None, line),
    }
}

/// 開始時刻と同じ秒の行で、次のstepの先頭とみなす書き出し。
const STEP_MARKERS: [&str; 3] = [
    "##[group]Run ",
    "Post job cleanup.",
    "Cleaning up orphan processes",
];

/// jobの生ログをstepごとに分ける。各行の時刻とstepの開始時刻を照らし合わせ、
/// 開始時刻と同じ秒の行は`STEP_MARKERS`で始まる場合だけ次のstepへ進める。
pub fn split_log(raw: &str, steps: &[Step]) -> JobLog {
    let mut ordered: Vec<&Step> = steps.iter().collect();
    ordered.sort_by_key(|s| s.number);
    let starts: Vec<Option<i64>> = ordered
        .iter()
        .map(|s| s.started_at.as_deref().and_then(parse_timestamp))
        .collect();

    let mut log = JobLog::default();
    let mut current = 0usize;
    for raw_line in raw.lines() {
        let clean = strip_ansi(raw_line);
        let (ts, text) = split_timestamp(&clean);
        if let Some(ts) = ts {
            // 同じ秒に始まるstepが続く場合、先頭の書き出し1行につき1つだけ進める。
            let mut advanced_by_group = false;
            while let Some(next_start) = starts.get(current + 1).copied().flatten() {
                if ts > next_start {
                    current += 1;
                } else if ts == next_start
                    && !advanced_by_group
                    && STEP_MARKERS.iter().any(|m| text.starts_with(m))
                {
                    current += 1;
                    advanced_by_group = true;
                } else {
                    break;
                }
            }
        }
        let text = text.to_string();
        if let Some(step) = ordered.get(current) {
            log.offsets.entry(step.number).or_insert(log.lines.len());
            log.steps.entry(step.number).or_default().push(text.clone());
        }
        log.lines.push(text);
    }
    log
}

fn push(lines: &mut Vec<(String, CiLine)>, text: String, line: CiLine) {
    lines.push((text, line));
}

const EMPTY: CiLine = CiLine {
    node: None,
    parent: None,
    job: None,
    step: None,
    links: None,
};

/// CI欄の行と、行ごとのツリー位置を返す。
pub fn render(view: &View) -> Vec<(String, CiLine)> {
    let mut lines = Vec::new();
    let mut header = format!("CI  対象: {}", view.branch);
    if let Some((remaining, limit)) = view.rate {
        header.push_str(&format!("   API {remaining}/{limit}"));
    }
    if let Some(updated) = view.updated_at {
        header.push_str(&format!(
            "   {}前に更新",
            format_duration(view.now - updated)
        ));
    }
    push(&mut lines, header, EMPTY);

    let runs = match view.runs {
        None | Some(Fetch::Loading) => {
            push(&mut lines, "  取得中…".to_string(), EMPTY);
            return lines;
        }
        Some(Fetch::Failed(err)) => {
            push(&mut lines, format!("  取得できません: {err}"), EMPTY);
            return lines;
        }
        Some(Fetch::Loaded(runs)) => merge_runs(runs, view.older),
    };
    if runs.is_empty() {
        push(&mut lines, "  runはありません".to_string(), EMPTY);
    }

    let rows: Vec<[String; COLUMNS.len()]> = runs
        .iter()
        .map(|r| run_cells(r, view.jobs.get(&r.id), view.now))
        .collect();
    if rows.is_empty() {
        return lines;
    }
    let mut widths = COLUMNS.map(display_width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(display_width(cell));
        }
    }
    // 最後の列は揃える必要がないため埋めない。
    let join = |cells: [&str; COLUMNS.len()]| {
        let last = COLUMNS.len() - 1;
        let mut text = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                text.push_str("  ");
            }
            if i == last {
                text.push_str(cell);
            } else {
                text.push_str(&pad(cell, widths[i]));
            }
        }
        text
    };
    let table_width = widths.iter().sum::<usize>() + 2 * (COLUMNS.len() - 1);
    let separator = format!("  {}", "╌".repeat(table_width));
    push(&mut lines, format!("  {}", join(COLUMNS)), EMPTY);
    for (i, (run, row)) in runs.iter().zip(&rows).enumerate() {
        if i > 0 {
            push(&mut lines, separator.clone(), EMPTY);
        }
        let node = Node::Run(run.id);
        let open = view.expanded.contains(&node);
        let line = CiLine {
            node: Some(node),
            ..EMPTY
        };
        let cells = row.each_ref().map(String::as_str);
        push(
            &mut lines,
            format!("{} {}", if open { "▾" } else { "▸" }, join(cells)),
            line,
        );
        // タイトルは長いため2行目に置き、列の幅を広げないようにする。
        push(
            &mut lines,
            format!("    {}", truncate(&run.display_title, TITLE_WIDTH)),
            line,
        );
        if open {
            render_jobs(&mut lines, view, run.id);
        }
    }
    let more = match view.more {
        More::Available => Some(format!("▸ さらに読み込む（{}件を表示中）", runs.len())),
        More::Loading => Some("  さらに読み込み中…".to_string()),
        More::Failed(err) => Some(format!("▸ さらに読み込めません（Enterで再試行）: {err}")),
        More::Exhausted => None,
    };
    let has_more = more.is_some();
    if let Some(text) = more {
        push(&mut lines, separator.clone(), EMPTY);
        push(
            &mut lines,
            text,
            CiLine {
                node: Some(Node::More),
                ..EMPTY
            },
        );
    }
    // 読み足した後は、最新のページだけに戻す行を出す。
    if !view.older.is_empty() {
        let latest = match view.runs {
            Some(Fetch::Loaded(latest)) => latest.len(),
            _ => 0,
        };
        if !has_more {
            push(&mut lines, separator, EMPTY);
        }
        push(
            &mut lines,
            format!("▴ 最新{latest}件に戻す"),
            CiLine {
                node: Some(Node::Less),
                ..EMPTY
            },
        );
    }
    lines
}

/// runの1行目の列。GitHub Actionsの画面と同じ項目を、状態を先頭にして並べる。
const COLUMNS: [&str; 6] = ["Status", "Workflow", "Event", "Branch", "Actor", "Duration"];

/// 2行目に出すタイトルの最大表示幅。
const TITLE_WIDTH: usize = 100;

fn run_cells(run: &Run, jobs: Option<&Fetch<Vec<Job>>>, now: i64) -> [String; COLUMNS.len()] {
    let state = run.state_with_jobs(jobs);
    let workflow = run.name.as_deref().unwrap_or("workflow");
    [
        format!("{} {}", state.icon(), state.label()),
        truncate(&format!("{workflow} #{}", run.run_number), 24),
        // GitHubのevent名で最も長い`pull_request_review_comment`（27文字）も切らずに出す。
        truncate(run.event_label(), 28),
        truncate(run.head_branch.as_deref().unwrap_or("-"), 32),
        truncate(run.actor.as_ref().map_or("-", |a| a.login.as_str()), 16),
        run_duration(state, jobs, now),
    ]
}

fn render_jobs(lines: &mut Vec<(String, CiLine)>, view: &View, run: u64) {
    let parent = Some(Node::Run(run));
    if let Some(Fetch::Loaded(links)) = view.links.get(&run)
        && *links != Links::default()
    {
        let line = CiLine {
            parent,
            links: Some(run),
            ..EMPTY
        };
        push(lines, link_line(links).0, line);
    }
    let message = |text: &str| (format!("    {text}"), CiLine { parent, ..EMPTY });
    let jobs = match view.jobs.get(&run) {
        None | Some(Fetch::Loading) => return lines.push(message("取得中…")),
        Some(Fetch::Failed(err)) => return lines.push(message(&format!("取得できません: {err}"))),
        Some(Fetch::Loaded(jobs)) => jobs,
    };
    if jobs.is_empty() {
        lines.push(message("jobはありません"));
    }
    for job in jobs {
        let node = Node::Job(job.id);
        let open = view.expanded.contains(&node);
        let state = job.state();
        let mut text = format!(
            "  {} {} {}  {}",
            if open { "▾" } else { "▸" },
            state.icon(),
            job.name,
            state.label()
        );
        if let Some(time) = elapsed(
            job.started_at.as_deref(),
            job.completed_at.as_deref(),
            view.now,
        ) {
            text.push_str(&format!("  {time}"));
        }
        push(
            lines,
            text,
            CiLine {
                node: Some(node),
                parent,
                job: Some(job.id),
                step: None,
                links: None,
            },
        );
        if open {
            render_steps(lines, view, job);
        }
    }
}

fn render_steps(lines: &mut Vec<(String, CiLine)>, view: &View, job: &Job) {
    let parent = Some(Node::Job(job.id));
    for step in &job.steps {
        let node = Node::Step {
            job: job.id,
            number: step.number,
        };
        let open = view.expanded.contains(&node);
        let state = step.state();
        let arrow = if open { "▾" } else { "▸" };
        let mut text = format!("    {arrow} {} {}", state.icon(), step.name);
        if state.is_active() {
            text.push_str(&format!("  {}", state.label()));
        }
        if state != State::Queued
            && let Some(time) = elapsed(
                step.started_at.as_deref(),
                step.completed_at.as_deref(),
                view.now,
            )
        {
            text.push_str(&format!("  {time}"));
        }
        push(
            lines,
            text,
            CiLine {
                node: Some(node),
                parent,
                job: Some(job.id),
                step: Some(step.number),
                links: None,
            },
        );
        if open {
            render_log(lines, view, job, step.number);
        }
    }
}

fn render_log(lines: &mut Vec<(String, CiLine)>, view: &View, job: &Job, step: u64) {
    let line = CiLine {
        node: None,
        parent: Some(Node::Step {
            job: job.id,
            number: step,
        }),
        job: Some(job.id),
        step: Some(step),
        links: None,
    };
    let indent = "        ";
    if job.state().is_active() {
        lines.push((format!("{indent}（ログはjob完了後に表示）"), line));
        return;
    }
    match view.logs.get(&job.id) {
        None | Some(Fetch::Loading) => lines.push((format!("{indent}取得中…"), line)),
        Some(Fetch::Failed(err)) => lines.push((format!("{indent}取得できません: {err}"), line)),
        Some(Fetch::Loaded(log)) => {
            let empty = Vec::new();
            let step_lines = log.steps.get(&step).unwrap_or(&empty);
            if step_lines.is_empty() {
                lines.push((format!("{indent}（ログなし）"), line));
                return;
            }
            let skip = step_lines.len().saturating_sub(LOG_TAIL);
            if skip > 0 {
                lines.push((format!("{indent}…（{skip}行省略。o で全文）"), line));
            }
            for text in &step_lines[skip..] {
                lines.push((format!("{indent}{text}"), line));
            }
        }
    }
}

/// 失敗したrunを開いたときに、自動で展開する失敗job・stepを返す。
pub fn failure_path(jobs: &[Job]) -> Vec<Node> {
    let mut nodes = Vec::new();
    for job in jobs.iter().filter(|j| j.state() == State::Failure) {
        nodes.push(Node::Job(job.id));
        for step in job.steps.iter().filter(|s| s.state() == State::Failure) {
            nodes.push(Node::Step {
                job: job.id,
                number: step.number,
            });
        }
    }
    nodes
}

/// `gh api -i`の出力を、HTTP status・ETag・本文に分ける。
pub fn parse_http(output: &str) -> Option<(u16, Option<String>, &str)> {
    let (head, body) = output
        .split_once("\r\n\r\n")
        .or_else(|| output.split_once("\n\n"))
        .unwrap_or((output, ""));
    let mut head_lines = head.lines();
    let status = head_lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let etag = head_lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("etag")
            .then(|| value.trim().to_string())
    });
    Some((status, etag, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(number: u64, name: &str, status: &str, conclusion: Option<&str>, start: &str) -> Step {
        Step {
            number,
            name: name.to_string(),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
            started_at: Some(start.to_string()),
            completed_at: None,
        }
    }

    #[test]
    fn parse_timestamp_handles_fraction_and_rejects_garbage() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("2000-03-01T00:00:01Z"), Some(951_868_801));
        assert_eq!(
            parse_timestamp("2000-03-01T00:00:01.1234567Z"),
            Some(951_868_801)
        );
        assert_eq!(parse_timestamp("not a time"), None);
    }

    #[test]
    fn format_duration_uses_largest_units() {
        assert_eq!(format_duration(45), "45秒");
        assert_eq!(format_duration(192), "3分12秒");
        assert_eq!(format_duration(3_720), "1時間02分");
        assert_eq!(format_duration(-5), "0秒");
    }

    #[test]
    fn state_maps_api_values() {
        assert_eq!(State::from_api("queued", None), State::Queued);
        assert_eq!(State::from_api("waiting", None), State::Queued);
        assert_eq!(State::from_api("in_progress", None), State::Running);
        assert_eq!(
            State::from_api("completed", Some("success")),
            State::Success
        );
        assert_eq!(
            State::from_api("completed", Some("timed_out")),
            State::Failure
        );
        assert_eq!(
            State::from_api("completed", Some("cancelled")),
            State::Cancelled
        );
    }

    #[test]
    fn split_log_assigns_lines_to_steps_and_strips_escapes() {
        let at = |sec: u32| format!("2030-01-01T00:00:{sec:02}Z");
        let steps = [
            step(1, "Set up job", "completed", Some("success"), &at(5)),
            step(2, "Build", "completed", Some("success"), &at(5)),
            step(3, "Test", "completed", Some("failure"), &at(5)),
            step(4, "Post Build", "completed", Some("success"), &at(9)),
            step(5, "Complete job", "completed", Some("success"), &at(9)),
        ];
        let raw = "\u{feff}2030-01-01T00:00:05.0Z Current runner version\n\
                   2030-01-01T00:00:05.0Z ##[group]Runner Image\n\
                   2030-01-01T00:00:05.1Z ##[group]Run cargo build\n\
                   2030-01-01T00:00:05.2Z \u{1b}[1m\u{1b}[32mCompiling\u{1b}[0m demo\r\n\
                   2030-01-01T00:00:05.3Z ##[group]Run cargo test\n\
                   2030-01-01T00:00:09.0Z ##[error]test failed\n\
                   2030-01-01T00:00:09.1Z Post job cleanup.\n\
                   2030-01-01T00:00:09.2Z Cleaning up orphan processes";
        let log = split_log(raw, &steps);

        assert_eq!(
            log.steps[&1],
            vec!["Current runner version", "##[group]Runner Image"]
        );
        assert_eq!(
            log.steps[&2],
            vec!["##[group]Run cargo build", "Compiling demo"]
        );
        assert_eq!(
            log.steps[&3],
            vec!["##[group]Run cargo test", "##[error]test failed"]
        );
        assert_eq!(log.steps[&4], vec!["Post job cleanup."]);
        assert_eq!(log.steps[&5], vec!["Cleaning up orphan processes"]);
        assert_eq!(log.offsets[&3], 4);
        assert_eq!(log.lines.len(), 8);
    }

    fn sample_jobs() -> Vec<Job> {
        vec![Job {
            id: 10,
            name: "build".to_string(),
            status: "completed".to_string(),
            conclusion: Some("failure".to_string()),
            started_at: Some("2030-01-01T00:00:00Z".to_string()),
            completed_at: Some("2030-01-01T00:01:00Z".to_string()),
            steps: vec![
                Step {
                    completed_at: Some("2030-01-01T00:00:20Z".to_string()),
                    ..step(
                        1,
                        "Set up",
                        "completed",
                        Some("success"),
                        "2030-01-01T00:00:00Z",
                    )
                },
                Step {
                    completed_at: Some("2030-01-01T00:01:00Z".to_string()),
                    ..step(
                        2,
                        "Test",
                        "completed",
                        Some("failure"),
                        "2030-01-01T00:00:20Z",
                    )
                },
            ],
        }]
    }

    #[test]
    fn render_expands_tree_and_tails_step_logs() {
        let runs = Fetch::Loaded(vec![Run {
            id: 1,
            name: Some("CI".to_string()),
            display_title: "demo change".to_string(),
            head_branch: Some("feat/x".to_string()),
            status: "completed".to_string(),
            conclusion: Some("failure".to_string()),
            run_started_at: Some("2029-12-31T23:59:20Z".to_string()),
            updated_at: Some("2030-01-01T00:01:05Z".to_string()),
            run_number: 7,
            event: "pull_request".to_string(),
            actor: Some(Actor {
                login: "octocat".to_string(),
            }),
            head_sha: String::new(),
            tag: false,
        }]);
        let jobs = HashMap::from([(1, Fetch::Loaded(sample_jobs()))]);
        let mut log = JobLog::default();
        log.steps
            .insert(2, (0..45).map(|i| format!("line {i}")).collect());
        let logs = HashMap::from([(10, Fetch::Loaded(log))]);
        let mut expanded: HashSet<Node> = failure_path(&sample_jobs()).into_iter().collect();
        expanded.insert(Node::Run(1));
        let view = View {
            branch: "feat/x",
            runs: Some(&runs),
            older: &[],
            more: &More::Exhausted,
            jobs: &jobs,
            links: &HashMap::new(),
            logs: &logs,
            expanded: &expanded,
            now: parse_timestamp("2030-01-01T00:02:00Z").unwrap(),
            rate: Some((4990, 5000)),
            updated_at: parse_timestamp("2030-01-01T00:01:48Z"),
        };
        let lines = render(&view);
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();

        assert_eq!(text[0], "CI  対象: feat/x   API 4990/5000   12秒前に更新");
        assert_eq!(
            text[1],
            "  Status  Workflow  Event         Branch  Actor    Duration"
        );
        assert_eq!(
            text[2],
            "▾ ✗ 失敗  CI #7     pull_request  feat/x  octocat  1分00秒"
        );
        assert_eq!(text[3], "    demo change");
        assert_eq!(lines[1].1, EMPTY);
        assert_eq!(lines[2].1.node, Some(Node::Run(1)));
        assert_eq!(lines[3].1.node, Some(Node::Run(1)));
        assert_eq!(text[4], "  ▾ ✗ build  失敗  1分00秒");
        assert_eq!(text[5], "    ▸ ✓ Set up  20秒");
        assert_eq!(text[6], "    ▾ ✗ Test  40秒");
        assert_eq!(text[7], "        …（5行省略。o で全文）");
        assert_eq!(text[8], "        line 5");
        assert_eq!(*text.last().unwrap(), "        line 44");
        assert_eq!(lines[6].1.parent, Some(Node::Job(10)));
        assert_eq!(lines[8].1.node, None);
        assert_eq!(lines[8].1.step, Some(2));
    }

    fn run(id: u64, status: &str, conclusion: Option<&str>, branch: &str, event: &str) -> Run {
        Run {
            id,
            name: Some("CI".to_string()),
            display_title: format!("change {id}"),
            head_branch: Some(branch.to_string()),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
            run_started_at: Some("2030-01-01T00:00:00Z".to_string()),
            updated_at: Some("2030-01-01T00:00:30Z".to_string()),
            run_number: id,
            event: event.to_string(),
            actor: Some(Actor {
                login: "octocat".to_string(),
            }),
            head_sha: String::new(),
            tag: false,
        }
    }

    #[test]
    fn render_aligns_run_columns_by_display_width() {
        let runs = Fetch::Loaded(vec![
            run(
                12,
                "in_progress",
                None,
                "feat/long-branch-name",
                "pull_request",
            ),
            run(11, "completed", Some("cancelled"), "main", "push"),
            run(10, "queued", None, "main", "workflow_dispatch"),
        ]);
        let empty_jobs = HashMap::new();
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let view = View {
            branch: "全branch",
            runs: Some(&runs),
            older: &[],
            more: &More::Exhausted,
            jobs: &empty_jobs,
            links: &HashMap::new(),
            logs: &empty_logs,
            expanded: &expanded,
            now: parse_timestamp("2030-01-01T00:01:00Z").unwrap(),
            rate: None,
            updated_at: None,
        };
        let lines = render(&view);
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();

        // 見出し、run3件（各2行）、run間の区切り2本。
        assert_eq!(text.len(), 1 + 1 + 3 * 2 + 2, "{text:?}");
        assert!(text[4].starts_with("  ╌") && text[7].starts_with("  ╌"));
        assert_eq!(lines[4].1, EMPTY);
        assert_eq!(text[3], "    change 12");
        // 全角の状態名でも、後ろの列（Workflow）の開始位置がそろう。
        let workflow_col: Vec<usize> = [1, 2, 5, 8]
            .iter()
            .map(|&i| {
                let line = text[i];
                let at = line.find("Workflow").or_else(|| line.find("CI #")).unwrap();
                display_width(&line[..at])
            })
            .collect();
        assert!(workflow_col.windows(2).all(|w| w[0] == w[1]), "{text:?}");
        // jobを取得するまでDurationは分からない。
        assert!(text[2].contains("● 実行中") && text[2].ends_with('…'));
        assert!(text[5].contains("⊘ キャンセル"));
        assert!(text[8].contains("◌ 保留") && text[8].contains("workflow_dispatch"));
    }

    #[test]
    fn queued_run_follows_running_jobs() {
        let queued = run(1, "queued", None, "main", "push");
        let mut jobs = sample_jobs();
        assert_eq!(queued.state_with_jobs(None), State::Queued);
        assert_eq!(
            queued.state_with_jobs(Some(&Fetch::Loaded(jobs.clone()))),
            State::Queued
        );
        jobs[0].status = "in_progress".to_string();
        jobs[0].conclusion = None;
        let jobs = Fetch::Loaded(jobs);
        assert_eq!(queued.state_with_jobs(Some(&jobs)), State::Running);
        // 完了済みのrunは一覧の結論を優先する。
        let done = run(2, "completed", Some("success"), "main", "push");
        assert_eq!(done.state_with_jobs(Some(&jobs)), State::Success);

        let runs = Fetch::Loaded(vec![queued]);
        let all_jobs = HashMap::from([(1, jobs)]);
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let view = View {
            branch: "main",
            runs: Some(&runs),
            older: &[],
            more: &More::Exhausted,
            jobs: &all_jobs,
            links: &HashMap::new(),
            logs: &empty_logs,
            expanded: &expanded,
            now: 0,
            rate: None,
            updated_at: None,
        };
        assert!(render(&view)[2].0.contains("● 実行中"));
    }

    fn timed_job(status: &str, conclusion: Option<&str>, start: &str, end: Option<&str>) -> Job {
        Job {
            id: 1,
            name: "job".to_string(),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
            started_at: Some(format!("2030-01-01T00:{start}Z")),
            completed_at: end.map(|e| format!("2030-01-01T00:{e}Z")),
            steps: Vec::new(),
        }
    }

    #[test]
    fn run_duration_counts_only_while_jobs_ran() {
        let at = |t: &str| parse_timestamp(&format!("2030-01-01T00:{t}Z")).unwrap();
        // 並列のjobは最初の開始から最後の終了まで。スキップしたjobは数えない。
        let done = Fetch::Loaded(vec![
            timed_job("completed", Some("success"), "01:00", Some("02:00")),
            timed_job("completed", Some("success"), "01:30", Some("03:10")),
            timed_job("completed", Some("skipped"), "09:00", Some("09:00")),
        ]);
        assert_eq!(
            run_duration(State::Success, Some(&done), at("20:00")),
            "2分10秒"
        );
        // 実行中は今の時刻まで。保留のjobの時刻は使わない。
        let running = Fetch::Loaded(vec![
            timed_job("queued", None, "00:10", None),
            timed_job("in_progress", None, "01:00", None),
        ]);
        assert_eq!(
            run_duration(State::Running, Some(&running), at("01:45")),
            "45秒"
        );
        // どのjobも始まっていない保留のrunは時間を出さない。
        let queued = Fetch::Loaded(vec![timed_job("queued", None, "00:10", None)]);
        assert_eq!(run_duration(State::Queued, Some(&queued), at("05:00")), "-");
        assert_eq!(run_duration(State::Success, None, 0), "…");
        assert_eq!(run_duration(State::Success, Some(&Fetch::Loading), 0), "…");
    }

    #[test]
    fn merge_runs_appends_older_without_duplicates() {
        let latest = [
            run(5, "queued", None, "main", "push"),
            run(4, "queued", None, "main", "push"),
        ];
        let older = [
            run(4, "queued", None, "main", "push"),
            run(3, "queued", None, "main", "push"),
        ];
        let ids: Vec<u64> = merge_runs(&latest, &older).iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![5, 4, 3]);
    }

    #[test]
    fn render_offers_more_until_exhausted() {
        let runs = Fetch::Loaded(vec![run(2, "completed", Some("success"), "main", "push")]);
        let older = [run(1, "completed", Some("success"), "main", "push")];
        let empty_jobs = HashMap::new();
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let render_with = |more: &More| {
            render(&View {
                branch: "main",
                runs: Some(&runs),
                older: &older,
                more,
                jobs: &empty_jobs,
                links: &HashMap::new(),
                logs: &empty_logs,
                expanded: &expanded,
                now: 0,
                rate: None,
                updated_at: None,
            })
        };

        let lines = render_with(&More::Available);
        let more = &lines[lines.len() - 2];
        assert_eq!(more.0, "▸ さらに読み込む（2件を表示中）");
        assert_eq!(more.1.node, Some(Node::More));
        assert!(lines.iter().any(|(t, _)| t == "    change 1"));
        // 読み足した後は、最新のページへ戻す行が末尾に出る。
        let last = lines.last().unwrap();
        assert_eq!(last.0, "▴ 最新1件に戻す");
        assert_eq!(last.1.node, Some(Node::Less));

        let failed = render_with(&More::Failed("HTTP 502".to_string()));
        assert_eq!(failed[failed.len() - 2].1.node, Some(Node::More));

        let done = render_with(&More::Exhausted);
        assert!(done.iter().all(|(_, l)| l.node != Some(Node::More)));
        assert_eq!(done.last().unwrap().1.node, Some(Node::Less));
        assert_eq!(done[done.len() - 3].0, "    change 1");
    }

    #[test]
    fn render_hides_less_until_older_runs_are_loaded() {
        let runs = Fetch::Loaded(vec![run(2, "completed", Some("success"), "main", "push")]);
        let empty_jobs = HashMap::new();
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let lines = render(&View {
            branch: "main",
            runs: Some(&runs),
            older: &[],
            more: &More::Available,
            jobs: &empty_jobs,
            links: &HashMap::new(),
            logs: &empty_logs,
            expanded: &expanded,
            now: 0,
            rate: None,
            updated_at: None,
        });
        assert!(lines.iter().all(|(_, l)| l.node != Some(Node::Less)));
    }

    #[test]
    fn truncate_and_pad_use_display_width() {
        assert_eq!(display_width("成功"), 4);
        assert_eq!(truncate("日本語のタイトル", 7), "日本語…");
        assert_eq!(truncate("short", 7), "short");
        assert_eq!(pad("失敗", 6), "失敗  ");
    }

    #[test]
    fn render_reports_loading_and_errors() {
        let empty_jobs = HashMap::new();
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let failed = Fetch::Failed("gh not found".to_string());
        let view = View {
            branch: "main",
            runs: Some(&failed),
            older: &[],
            more: &More::Exhausted,
            jobs: &empty_jobs,
            links: &HashMap::new(),
            logs: &empty_logs,
            expanded: &expanded,
            now: 0,
            rate: None,
            updated_at: None,
        };
        let lines = render(&view);
        assert_eq!(lines[1].0, "  取得できません: gh not found");
    }

    #[test]
    fn target_cycles_through_all_current_and_main() {
        assert_eq!(Target::default(), Target::All);
        assert_eq!(Target::All.next(), Target::Current);
        assert_eq!(Target::Current.next(), Target::Main);
        assert_eq!(Target::Main.next(), Target::All);
        assert_eq!(
            Target::Current.label("main"),
            "今のbranch main だけ（m でmainだけ）"
        );
        assert_ne!(Target::Current.label("main"), Target::Main.label("main"));
        assert!(Target::All.label("feat/x").starts_with("全branch"));
    }

    #[test]
    fn poll_due_does_not_depend_on_active_runs() {
        assert!(!poll_due(None, 100, 30));
        assert!(!poll_due(Some(80), 100, 30));
        assert!(poll_due(Some(70), 100, 30));
    }

    #[test]
    fn parse_http_reads_status_etag_and_body() {
        let ok = "HTTP/2.0 200 OK\r\nEtag: W/\"abc\"\r\nX-Other: 1\r\n\r\n{\"a\":1}";
        assert_eq!(
            parse_http(ok),
            Some((200, Some("W/\"abc\"".to_string()), "{\"a\":1}"))
        );
        let not_modified = "HTTP/2.0 304 Not Modified\r\nEtag: \"x\"\r\n\r\n";
        assert_eq!(parse_http(not_modified).map(|r| r.0), Some(304));
        assert_eq!(parse_http(""), None);
    }

    #[test]
    fn event_label_marks_tag_pushes_and_keeps_other_events() {
        let tags = HashSet::from(["v1.2.0".to_string()]);
        let mut runs = vec![
            run(1, "completed", Some("success"), "v1.2.0", "push"),
            run(2, "completed", Some("success"), "main", "push"),
            // タグと同じ名前でも、push以外のeventはタグのpushではない。
            run(
                3,
                "completed",
                Some("success"),
                "v1.2.0",
                "workflow_dispatch",
            ),
            run(4, "completed", Some("success"), "main", "schedule"),
            run(5, "completed", Some("success"), "main", ""),
        ];
        mark_tags(&mut runs, &tags);
        let labels: Vec<&str> = runs.iter().map(Run::event_label).collect();
        assert_eq!(
            labels,
            ["push (tag)", "push", "workflow_dispatch", "schedule", "-"]
        );
    }

    #[test]
    fn render_shows_long_event_names_without_truncation() {
        let runs = Fetch::Loaded(vec![run(
            1,
            "completed",
            Some("success"),
            "main",
            "pull_request_review_comment",
        )]);
        let empty_jobs = HashMap::new();
        let empty_logs = HashMap::new();
        let expanded = HashSet::new();
        let view = View {
            branch: "main",
            runs: Some(&runs),
            older: &[],
            more: &More::Exhausted,
            jobs: &empty_jobs,
            links: &HashMap::new(),
            logs: &empty_logs,
            expanded: &expanded,
            now: 0,
            rate: None,
            updated_at: None,
        };
        let lines = render(&view);
        assert!(
            lines
                .iter()
                .any(|(text, _)| text.contains("pull_request_review_comment"))
        );
    }

    #[test]
    fn links_keep_same_repository_without_duplicates() {
        let body = r#"{"data":{"repository":{"id":"R1","object":{"associatedPullRequests":{"nodes":[
            {"number":12,"repository":{"id":"R1"},"closingIssuesReferences":{"nodes":[
                {"number":3,"repository":{"id":"R1"}},
                {"number":4,"repository":{"id":"R2"}}]}},
            {"number":90,"repository":{"id":"R2"},"closingIssuesReferences":{"nodes":[
                {"number":5,"repository":{"id":"R1"}}]}},
            {"number":13,"repository":{"id":"R1"},"closingIssuesReferences":{"nodes":[
                {"number":3,"repository":{"id":"R1"}},
                {"number":6,"repository":{"id":"R1"}}]}}]}}}}}"#;
        let links = serde_json::from_str::<LinksResponse>(body).unwrap().links();
        assert_eq!(
            links,
            Links {
                prs: vec![12, 13],
                issues: vec![3, 6],
            }
        );

        // commitが見つからない、またはPRに属さないcommitでは関連なし。
        let body = r#"{"data":{"repository":{"id":"R1","object":null}}}"#;
        let links = serde_json::from_str::<LinksResponse>(body).unwrap().links();
        assert_eq!(links, Links::default());
    }

    #[test]
    fn link_at_opens_number_under_cursor_or_first_pr() {
        let links = Links {
            prs: vec![12],
            issues: vec![3, 45],
        };
        let (text, _) = link_line(&links);
        assert_eq!(text, "  ↳ PR #12  Issue #3 #45");
        let col = |needle: &str| text.find(needle).unwrap();
        assert_eq!(link_at(&links, col("#12")), Some(Link::Pr(12)));
        assert_eq!(link_at(&links, col("#3") + 1), Some(Link::Issue(3)));
        assert_eq!(link_at(&links, col("#45") + 2), Some(Link::Issue(45)));
        assert_eq!(link_at(&links, col("Issue")), Some(Link::Pr(12)));
        assert_eq!(link_at(&links, 0), Some(Link::Pr(12)));

        // PRが無ければIssueだけを出し、番号の外ではIssueを開く。
        let issues_only = Links {
            prs: vec![],
            issues: vec![7],
        };
        assert_eq!(link_line(&issues_only).0, "  ↳ Issue #7");
        assert_eq!(link_at(&issues_only, 0), Some(Link::Issue(7)));
        assert_eq!(link_at(&Links::default(), 0), None);
    }

    #[test]
    fn render_shows_links_only_when_expanded_run_has_them() {
        let runs = Fetch::Loaded(vec![run(1, "completed", Some("success"), "main", "push")]);
        let jobs = HashMap::from([(1, Fetch::Loaded(Vec::new()))]);
        let open = HashSet::from([Node::Run(1)]);
        let render_with = |links: &HashMap<u64, Fetch<Links>>, expanded: &HashSet<Node>| {
            render(&View {
                branch: "main",
                runs: Some(&runs),
                older: &[],
                more: &More::Exhausted,
                jobs: &jobs,
                links,
                logs: &HashMap::new(),
                expanded,
                now: 0,
                rate: None,
                updated_at: None,
            })
        };
        let links_line = |lines: &[(String, CiLine)]| {
            lines.iter().find(|(_, line)| line.links.is_some()).cloned()
        };

        let loaded = HashMap::from([(
            1,
            Fetch::Loaded(Links {
                prs: vec![12],
                issues: vec![3],
            }),
        )]);
        let lines = render_with(&loaded, &open);
        let (text, line) = links_line(&lines).unwrap();
        assert_eq!(text, "  ↳ PR #12  Issue #3");
        assert_eq!(line.links, Some(1));
        assert_eq!(line.parent, Some(Node::Run(1)));
        assert_eq!(line.node, None);
        // 関連の行はjobの前に置く。
        let index = lines.iter().position(|(t, _)| *t == text).unwrap();
        assert_eq!(lines[index + 1].0, "    jobはありません");

        // 取得中・失敗・関連なしでは行を出さない。
        for fetch in [
            Fetch::Loading,
            Fetch::Failed("x".to_string()),
            Fetch::Loaded(Links::default()),
        ] {
            let lines = render_with(&HashMap::from([(1, fetch)]), &open);
            assert_eq!(links_line(&lines), None);
        }
        // 畳んだrunでは出さない。
        let lines = render_with(&loaded, &HashSet::new());
        assert_eq!(links_line(&lines), None);
    }
}
