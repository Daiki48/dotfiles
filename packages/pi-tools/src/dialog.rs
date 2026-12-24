// Pi の JSONL は隔離内とメモリだけで扱い、ホストでは選別した対話をプロジェクト別に保持する。
use super::*;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Seek},
    os::unix::fs::FileExt,
    thread,
    time::{Duration, Instant},
};

const WEEK: u64 = 7 * 86400;
const HISTORY: &str = "history.json";
const PENDING: &str = "pending.json";

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn project_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join(format!("dialog-{}", memory::project()?));
    if !dir.try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    Ok(dir)
}

fn clear(dir: &Path) -> Result<()> {
    for name in [PENDING, HISTORY] {
        let path = dir.join(name);
        if path.try_exists()? {
            private(&path, false)?;
            File::options()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?
                .set_len(0)?;
        }
    }
    Ok(())
}

pub(super) fn forget(root: &Path) -> Result<()> {
    let dir = project_dir(root)?;
    let _guard = memory::lock(&dir)?;
    clear(&dir)
}

#[derive(Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct Line {
    user: bool,
    text: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct History {
    updated: u64,
    work: String,
    binding: [u8; 32],
    lines: Vec<Line>,
}

// 一致時には部分置換せず、その発言と直後の返答を保存対象から外す。
fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "password",
        "passphrase",
        "credential",
        "access_key",
        "x-api-",
        "://",
        "パスフレーズ",
        "シークレット",
        "passwd",
        "secret",
        "token",
        "authorization",
        "bearer ",
        "api_key",
        "api-key",
        "apikey",
        "api key",
        "private key",
        "cookie",
        "ssh-",
        "sk-",
        "glpat-",
        "xox",
        "gho_",
        "ghp_",
        "github_pat_",
        "akia",
        "パスワード",
        "秘密鍵",
        "認証情報",
        "トークン",
        "apiキー",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || text
            .split(|c: char| !c.is_ascii_alphanumeric() && !"_-/+=".contains(c))
            .any(|s| s.len() >= 32)
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

fn important(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "決定",
        "訂正",
        "未完了",
        "未解決",
        "残り",
        "方針",
        "変更",
        "やめ",
        "代わり",
        "decided",
        "correction",
        "todo",
        "pending",
    ]
    .iter()
    .any(|s| lower.contains(s))
}

fn select(lines: Vec<Line>) -> Vec<Line> {
    // 直近の対話と、それより古い判断・訂正・残件を時系列順に残す。
    let mut recent = 0;
    let mut notes = 0;
    let mut result = Vec::new();
    for line in lines.into_iter().rev() {
        let size = line.text.len();
        if recent + size <= 8192 && result.len() < 24 {
            recent += size;
        } else if notes + size <= 4096 && important(&line.text) && result.len() < 32 {
            notes += size;
        } else {
            continue;
        }
        result.push(line);
    }
    result.reverse();
    result
}

fn extract(reader: impl BufRead) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    let mut blocked = false;
    for raw in reader.split(b'\n') {
        let raw = raw?;
        if raw.len() > 1024 * 1024 {
            blocked = true;
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<Value>(&raw) else {
            blocked = true;
            continue;
        };
        if entry["type"] != "message" {
            continue;
        }
        let msg = &entry["message"];
        // 結果自体は保存しない。値だけを抜き出した回答も次の入力まで除外する。
        if msg["role"] == "toolResult" {
            blocked |= sensitive(&msg["content"].to_string());
            continue;
        }
        let user = match msg["role"].as_str() {
            Some("user") => true,
            Some("assistant") if !blocked && msg["stopReason"] == "stop" => false,
            _ => continue,
        };
        let text = if let Some(s) = msg["content"].as_str() {
            s.to_owned()
        } else {
            msg["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "text")
                .filter_map(|v| v["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        };
        blocked = text.trim().is_empty() || text.len() > 4096 || sensitive(&text);
        if !blocked {
            lines.push(Line { user, text });
        }
    }
    Ok(select(lines))
}

fn seed(mut file: &File, lines: &[Line], model: &str) -> Result<()> {
    let uuid = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    let date = Command::new("/usr/bin/date")
        .env_clear()
        .args(["-u", "+%FT%TZ"])
        .output()?;
    ensure!(date.status.success(), "日時を取得できません");
    let stamp = std::str::from_utf8(&date.stdout)?.trim();
    let header =
        json!({"type":"session","version":3,"id":uuid.trim(),"timestamp":stamp,"cwd":"/work"});
    file.set_len(0)?;
    writeln!(file, "{header}")?;
    let mut parent = None;
    for (i, line) in lines.iter().enumerate() {
        let id = format!("{i:08x}");
        let mut msg = json!({"role":"user","content":[{"type":"text","text":line.text}],"timestamp":now()?*1000});
        if !line.user {
            let usage = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
            msg = json!({"role":"assistant","content":msg["content"],"timestamp":msg["timestamp"],"api":"openai-completions","provider":"local","model":model,"usage":usage,"stopReason":"stop"});
        }
        let entry =
            json!({"type":"message","id":id,"parentId":parent,"timestamp":stamp,"message":msg});
        writeln!(file, "{entry}")?;
        parent = Some(id);
    }
    Ok(())
}

pub(super) struct Dialog {
    pub(super) session: PathBuf,
    dir: PathBuf,
    guard: Option<File>,
    entries: Vec<History>,
}

impl History {
    fn check(&self, root: &Path) -> Result<PathBuf> {
        let session = root.join(memory::id(&self.work).map_err(anyhow::Error::msg)?);
        private(&session, true)?;
        ensure!(
            self.binding == memory::binding(&session, None)?,
            "作業場が一致しません"
        );
        ensure!(
            self.lines.len() <= 32
                && self
                    .lines
                    .iter()
                    .all(|l| l.text.len() <= 4096 && !sensitive(&l.text)),
            "対話を安全に復元できません"
        );
        Ok(session)
    }
}

fn load(dir: &Path, time: u64) -> Result<Vec<History>> {
    let path = dir.join(HISTORY);
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    private(&path, false)?;
    let len = fs::metadata(&path)?.len();
    if len == 0 {
        return Ok(vec![]);
    }
    ensure!(len <= 1024 * 1024, "対話履歴が大きすぎます");
    let mut entries: Vec<History> = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("対話履歴が不正です"))?;
    ensure!(
        entries.len() <= 9 && entries.iter().all(|h| h.updated <= time),
        "対話の件数または日時が不正です"
    );
    entries.retain(|h| time - h.updated < WEEK);
    Ok(entries)
}

pub(super) enum Next {
    Resume,
    Model,
    Quit,
}

impl Dialog {
    pub(super) fn temporary(root: &Path) -> Result<Self> {
        let session = new_work(root)?;
        let work = session.file_name().unwrap().to_string_lossy().into_owned();
        Ok(Self {
            session,
            dir: root.to_owned(),
            guard: None,
            entries: vec![History {
                updated: now()?,
                work,
                binding: [0; 32],
                lines: vec![],
            }],
        })
    }

    pub(super) fn open(root: &Path, new: bool) -> Result<Self> {
        let dir = project_dir(root)?;
        let guard = memory::lock(&dir)?;
        let mut entries = load(&dir, now()?)?;
        let session = if !new && let Some(history) = entries.first() {
            let session = history
                .check(root)
                .context("前回と同じ HEAD で開始するか、:PiNew を使ってください")?;
            eprintln!("前回の作業場と対話を復元します");
            session
        } else {
            let session = new_work(root)?;
            entries.insert(
                0,
                History {
                    updated: now()?,
                    work: session.file_name().unwrap().to_string_lossy().into_owned(),
                    binding: memory::binding(&session, None)?,
                    lines: vec![],
                },
            );
            entries.truncate(9);
            session
        };
        Ok(Self {
            session,
            dir,
            guard: Some(guard),
            entries,
        })
    }

    fn save(&mut self) -> Result<()> {
        let Some(guard) = &self.guard else {
            return Ok(());
        };
        let temp = self.dir.join(PENDING);
        if temp.try_exists()? {
            private(&temp, false)?;
        }
        let mut file = File::options()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        self.entries[0].updated = now()?;
        serde_json::to_writer(&mut file, &self.entries)?;
        file.sync_all()?;
        fs::rename(&temp, self.dir.join(HISTORY))?;
        guard.sync_all()?;
        Ok(())
    }

    pub(super) fn choose(&mut self) -> Result<()> {
        let root = self.dir.parent().unwrap();
        eprintln!("\n対話を選択（番号と Enter、空 Enter でキャンセル）");
        let mut choices = Vec::new();
        for (i, h) in self.entries.iter().enumerate() {
            if h.check(root).is_err() || now()?.saturating_sub(h.updated) >= WEEK {
                continue;
            }
            let title = h
                .lines
                .iter()
                .find(|l| l.user)
                .map(|l| l.text.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| "未入力".into());
            choices.push(i);
            eprintln!(
                "{} {} {}",
                choices.len(),
                if i == 0 { "*" } else { " " },
                title.chars().take(60).collect::<String>()
            );
        }
        let mut input = String::new();
        ensure!(
            std::io::stdin().read_line(&mut input)? > 0,
            "対話の選択が中断されました"
        );
        self.activate(&choices, &input)?;
        Ok(())
    }

    fn activate(&mut self, choices: &[usize], input: &str) -> Result<()> {
        let root = self.dir.parent().unwrap();
        if let Ok(n) = input.trim().parse::<usize>()
            && n > 0
            && let Some(&i) = choices.get(n - 1)
        {
            self.entries[..=i].rotate_right(1);
        }
        ensure!(
            now()?.saturating_sub(self.entries[0].updated) < WEEK,
            "対話の期限が切れました"
        );
        self.session = self.entries[0].check(root)?;
        Ok(())
    }

    pub(super) fn interact(
        &mut self,
        runtime: &Path,
        binary: &Path,
        p: &Profile,
        options: &Options,
    ) -> Result<()> {
        write_new(
            &runtime.join("resume.ts"),
            include_bytes!("resume.ts"),
            0o600,
        )?;
        while let Next::Resume = self.launch(runtime, binary, p, options, None)? {
            self.choose()?;
        }
        Ok(())
    }

    pub(super) fn launch(
        &mut self,
        runtime: &Path,
        binary: &Path,
        p: &Profile,
        options: &Options,
        mut server: Option<&mut servers::Server>,
    ) -> Result<Next> {
        eprintln!(
            "現在の作業場は ~/.pi-local/{}/work です",
            self.entries[0].work
        );
        let tmp = tempfile::NamedTempFile::new_in("/dev/shm")?;
        let mut cmd = sandbox::pi(&self.session, runtime, binary, p, options, Some(tmp.path()))?;
        let mut child = cmd.spawn()?;
        let result = (|| -> Result<Next> {
            let start = Instant::now();
            while tmp.as_file().metadata()?.len() == 0 {
                ensure!(
                    child.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(10),
                    "対話の隔離起動に失敗しました"
                );
                thread::sleep(Duration::from_millis(20));
            }
            let (mut file, path) = tmp.into_parts();
            path.close()?;
            seed(&file, &self.entries[0].lines, &p.model)?;
            self.save()?;
            writeln!(file, " ")?;
            let mut last = file.metadata()?.len();
            loop {
                let status = child.try_wait()?;
                let len = file.metadata()?.len();
                ensure!(len <= 32 * 1024 * 1024, "対話の一時領域が上限です");
                if len != last && len > 0 {
                    let mut end = [0];
                    file.read_exact_at(&mut end, len - 1)?;
                    if end[0] == b'\n' {
                        file.rewind()?;
                        let lines = extract(BufReader::new(std::io::Read::take(&mut file, len)))?;
                        if lines != self.entries[0].lines {
                            self.entries[0].lines = lines;
                            self.save()?;
                        }
                        last = len;
                    }
                }
                if let Some(status) = status {
                    ensure!(status.success(), "Pi が異常終了しました");
                    const MARKER: &[u8] = b"{\"type\":\"choose_dialog\"}\n";
                    let mut tail = [0; MARKER.len()];
                    file.read_exact_at(&mut tail, len.saturating_sub(MARKER.len() as u64))?;
                    return Ok(if tail == MARKER {
                        Next::Resume
                    } else if &tail == b"{\"type\":\"choose_models\"}\n" {
                        Next::Model
                    } else {
                        Next::Quit
                    });
                }
                if let Some(server) = server.as_deref_mut() {
                    server.alive()?;
                }
                thread::sleep(Duration::from_millis(200));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn message(role: &str, text: &str) -> Value {
        json!({"type":"message","message":{"role":role,"content":[{"type":"text","text":text}],"stopReason":"stop"}})
    }

    #[test]
    fn only_conversation_text_survives_round_trip() -> Result<()> {
        let events = [
            message("user", "決定 青を使う"),
            json!({"type":"message","message":{"role":"assistant","stopReason":"stop","content":[
                {"type":"thinking","text":"hidden-thought"},{"type":"toolCall","text":"hidden-args"},
                {"type":"text","text":"未完了 検査"}]}}),
            message("toolResult", "hidden-output"),
            message("user", "password=hidden-value"),
            message("assistant", "hidden-value"),
            message("user", "訂正 緑を使う"),
            message("assistant", "Bearer hidden-value"),
            json!({"type":"compaction","summary":"hidden-summary"}),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let lines = extract(raw.as_bytes())?;
        assert_eq!(lines.len(), 3);
        assert!(!serde_json::to_string(&lines)?.contains("hidden"));
        let mut file = tempfile::tempfile()?;
        seed(&file, &lines, "fixture")?;
        file.rewind()?;
        let restored = extract(BufReader::new(file))?;
        assert!(restored == lines);
        assert!(restored[0].user && !restored[1].user && restored[2].user);
        Ok(())
    }

    #[test]
    fn tool_secret_blocks_echo_until_next_user_message() -> Result<()> {
        let events = [
            message("user", "設定を確認"),
            message("toolResult", "PASSWORD: 1234"),
            message("toolResult", "ok"),
            message("assistant", "1234"),
            message("user", "残件を確認"),
            message("toolResult", "ok"),
            message("assistant", "検査が未完了"),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let lines = extract(raw.as_bytes())?;
        assert_eq!(lines.len(), 3);
        assert!(!serde_json::to_string(&lines)?.contains("1234"));
        assert_eq!(lines[2].text, "検査が未完了");
        Ok(())
    }

    #[test]
    fn retain_older_decision_correction_and_pending_in_order() {
        let notes = ["決定 A", "訂正 B", "未完了 C"];
        let items = notes
            .iter()
            .map(|s| s.to_string())
            .chain((0..60).map(|n| n.to_string()));
        let chosen = select(items.map(|text| Line { user: true, text }).collect());
        assert_eq!(chosen.len(), 27);
        for (i, note) in notes.iter().enumerate() {
            assert_eq!(&chosen[i].text, note);
        }
        assert_eq!(chosen.last().unwrap().text, "59");
        let large = select(
            (0..20)
                .map(|_| Line {
                    user: true,
                    text: "todo".repeat(1024),
                })
                .collect(),
        );
        assert_eq!(large.len(), 3);
    }

    #[test]
    fn history_expires_and_clear_does_not_follow_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join(HISTORY);
        let entries = [History {
            updated: 100,
            work: "1-2".into(),
            binding: [0; 32],
            lines: vec![],
        }];
        write_new(&path, &serde_json::to_vec(&entries)?, 0o600)?;
        assert_eq!(load(dir, 100 + 86400)?.len(), 1);
        assert!(load(dir, 99).is_err());
        assert!(load(dir, 100 + WEEK)?.is_empty());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(load(dir, 101).is_err() && clear(dir).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        symlink(&path, dir.join(PENDING))?;
        assert!(clear(dir).is_err());
        assert!(!fs::read(&path)?.is_empty());
        fs::rename(dir.join(PENDING), dir.join("link"))?;
        write_new(&dir.join(PENDING), b"synthetic", 0o600)?;
        clear(dir)?;
        assert!(fs::read(path)?.is_empty() && fs::read(dir.join(PENDING))?.is_empty());
        Ok(())
    }
}
