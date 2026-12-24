// 再開用の永続形式に自由記述欄を設けない。モデルへ渡すのは固定語彙だけ。
use super::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::Read;

const TTL: u64 = 7 * 86400;
const FILE: &str = "progress-v1.json";

pub(super) fn id(value: &str) -> Result<String, String> {
    if value.split_once('-').is_some_and(|(pid, time)| {
        !pid.is_empty()
            && !time.is_empty()
            && pid.len() <= 10
            && time.len() <= 39
            && pid.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit())
    }) {
        Ok(value.to_owned())
    } else {
        Err("作業場 ID が不正です".into())
    }
}

pub(super) fn lock(dir: &Path) -> Result<fs::File> {
    private(dir, true)?;
    let file = fs::File::open(dir)?;
    file.try_lock().context("作業場を排他利用できません")?;
    Ok(file)
}

fn clear(dir: &Path) -> Result<()> {
    let path = dir.join(FILE);
    private(&path, false)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_len(0)?;
    file.sync_all()?;
    Ok(())
}

pub(super) fn forget(dir: &Path) -> Result<()> {
    let _lock = lock(dir)?;
    clear(dir)
}

#[derive(Clone, Copy, Deserialize, Serialize, Default)]
pub(super) enum Stage {
    #[default]
    Pending,
    NoChange,
    CargoFailed,
    AcceptanceFailed,
    Passed,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    source: bool,
    tests: bool,
    docs: bool,
    other: bool,
    stage: Stage,
}

impl Summary {
    fn hint(&self) -> String {
        let mut areas = Vec::new();
        for (edited, area) in [
            (self.source, "実装"),
            (self.tests, "テスト"),
            (self.docs, "文書"),
            (self.other, "その他"),
        ] {
            if edited {
                areas.push(area);
            }
        }
        if areas.is_empty() {
            areas.push("不明");
        }
        let check = match self.stage {
            Stage::Pending => "未確認",
            Stage::NoChange => "Rust 差分なし",
            Stage::CargoFailed => "Cargo 不合格",
            Stage::AcceptanceFailed => "Cargo 合格、動作検査不合格",
            Stage::Passed => "指定検査合格",
        };
        format!(
            "前回までの変更区分は{}、直近の判定は{check}。現在のファイルを確認し、依頼に従って再検査してください。",
            areas.join("・")
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    created: u64,
    binding: [u8; 32],
    baseline: [u8; 32],
    summary: Summary,
}

fn git(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", env::var_os("HOME").context("HOME が必要です")?)
        .args(args)
        .output()?;
    ensure!(out.status.success(), "プロジェクトを確認できません");
    Ok(out.stdout)
}

pub(super) fn project() -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let path = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let meta = fs::metadata(std::ffi::OsStr::from_bytes(
        path.strip_suffix(b"\n")
            .context("Git の管理領域が不正です")?,
    ))?;
    let mut hash = Sha256::new();
    hash.update(path);
    hash.update(meta.dev().to_le_bytes());
    hash.update(meta.ino().to_le_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

// 未信頼の作業場内では Git を起動しない。呼び出し元の登録情報で基点も照合する。
pub(super) fn binding(dir: &Path, acceptance: Option<&Path>) -> Result<[u8; 32]> {
    use std::os::unix::ffi::OsStrExt;
    let head = git(&["rev-parse", "--verify", "HEAD"])?;
    let work = dir.join("work");
    let meta = fs::symlink_metadata(&work)?;
    ensure!(
        meta.is_dir() && meta.uid() == fs::metadata("/proc/self")?.uid(),
        "作業場を確認できません"
    );
    let mut fields = [b"worktree ".as_slice(), work.as_os_str().as_bytes()].concat();
    fields.extend_from_slice(b"\0HEAD ");
    fields.extend_from_slice(head.trim_ascii_end());
    fields.extend_from_slice(b"\0detached\0");
    let list = git(&["worktree", "list", "--porcelain", "-z"])?;
    ensure!(
        list.windows(fields.len())
            .enumerate()
            .any(|(i, part)| (i == 0 || list[i - 1] == 0) && part == fields),
        "同じプロジェクトと基点が必要です"
    );
    let mut hash = Sha256::new();
    hash.update(git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ])?);
    hash.update(fields);
    hash.update(meta.dev().to_le_bytes());
    hash.update(meta.ino().to_le_bytes());
    if let Some(path) = acceptance {
        std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
        hash.update([1]);
    }
    Ok(hash.finalize().into())
}

pub(super) struct Memory {
    dir: PathBuf,
    _lock: fs::File,
    record: Record,
}

impl Memory {
    pub(super) fn open(dir: &Path, options: &Options) -> Result<Option<Self>> {
        if !options.save && options.resume.is_none() {
            return Ok(None);
        }
        let guard = lock(dir)?;
        let binding = binding(dir, options.acceptance.as_deref())?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let record = if options.resume.is_some() {
            load(dir, binding, now)?
        } else {
            Record {
                created: now,
                binding,
                baseline: changes::Snapshot::read(dir)?
                    .rust_digest()
                    .try_into()
                    .expect("SHA-256"),
                summary: Summary::default(),
            }
        };
        let memory = Self {
            dir: dir.to_owned(),
            _lock: guard,
            record,
        };
        if options.save {
            memory.persist()?;
        }
        Ok(Some(memory))
    }

    fn persist(&self) -> Result<()> {
        let temp = self.dir.join(unique());
        write_new(&temp, &serde_json::to_vec(&self.record)?, 0o600)?;
        fs::rename(temp, self.dir.join(FILE))?;
        self._lock.sync_all()?;
        Ok(())
    }

    pub(super) fn baseline(&self) -> &[u8] {
        &self.record.baseline
    }
    pub(super) fn hint(&self) -> String {
        self.record.summary.hint()
    }

    pub(super) fn update(&mut self, stage: Stage, changes: changes::Changes) -> Result<()> {
        let s = &mut self.record.summary;
        s.source |= changes.source;
        s.tests |= changes.tests;
        s.docs |= changes.docs;
        s.other |= changes.other;
        s.stage = stage;
        self.persist()
    }
}

fn load(dir: &Path, binding: [u8; 32], now: u64) -> Result<Record> {
    let path = dir.join(FILE);
    private(&path, false)?;
    let file = fs::File::open(path)?;
    ensure!(file.metadata()?.len() <= 2048, "記録が大きすぎます");
    let record: Record = serde_json::from_reader(file.take(2049))
        .map_err(|_| anyhow::anyhow!("再開記録が無効です"))?;
    ensure!(
        record.binding == binding,
        "プロジェクト・基点・動作検査を確認してください"
    );
    ensure!(now >= record.created, "記録日時が不正です");
    if now - record.created >= TTL {
        clear(dir)?;
        anyhow::bail!("再開記録の期限が切れました");
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture(dir: &Path) -> Result<Memory> {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        Ok(Memory {
            dir: dir.to_owned(),
            _lock: lock(dir)?,
            record: Record {
                created: 100,
                binding: [42; 32],
                baseline: [7; 32],
                summary: Summary::default(),
            },
        })
    }

    #[test]
    fn only_selected_implementation_runs_record_progress() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let options = Options {
            dialog: false,
            new_dialog: false,
            auto: true,
            task: None,
            save: false,
            resume: None,
            metrics: false,
            tool_timeout: None,
            build_timeout: None,
            acceptance: None,
        };
        assert!(Memory::open(temp.path(), &options)?.is_none());
        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        for invalid in ["", "../1-2", "/1-2", "1-", "-2", "1-2/3", "1-2-3"] {
            assert!(id(invalid).is_err());
        }
        assert!(id(&unique()).is_ok());
        Ok(())
    }

    #[test]
    fn summary_is_bounded_and_replaced_under_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let mut memory = fixture(dir)?;
        let path = dir.join(FILE);
        let changes = changes::Changes {
            source: true,
            ..Default::default()
        };
        memory.update(Stage::CargoFailed, changes)?;
        assert!(memory.hint().contains("Cargo 不合格"));
        assert!(forget(dir).is_err());
        assert!(lock(dir).is_err());
        memory.update(
            Stage::Passed,
            changes::Changes {
                tests: true,
                ..Default::default()
            },
        )?;
        drop(memory);
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert!(load(dir, [43; 32], 100).is_err());
        assert!(load(dir, [42; 32], 99).is_err());
        let record = load(dir, [42; 32], 100 + TTL - 1)?;
        let hint = record.summary.hint();
        assert!(hint.contains("実装・テスト") && !hint.contains("不合格"));
        assert_eq!(record.baseline, [7; 32]);
        assert!(load(dir, [42; 32], 100 + TTL).is_err());
        assert!(fs::read(path)?.is_empty());
        Ok(())
    }

    #[test]
    fn reject_extra_text_links_and_shared_records() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let memory = fixture(dir)?;
        memory.persist()?;
        drop(memory);
        let path = dir.join(FILE);
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        value["summary"]["note"] = "private-fixture".into();
        fs::write(&path, serde_json::to_vec(&value)?)?;
        let error = load(dir, [42; 32], 100).err().unwrap();
        assert!(!error.to_string().contains("private-fixture"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(forget(dir).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let original = dir.join("original");
        fs::rename(&path, &original)?;
        symlink(&original, &path)?;
        assert!(forget(dir).is_err());
        fs::rename(&path, dir.join("link"))?;
        fs::hard_link(&original, &path)?;
        assert!(forget(dir).is_err());
        assert!(!fs::read(original)?.is_empty());
        Ok(())
    }
}
