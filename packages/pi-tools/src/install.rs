use super::*;
use sha2::{Digest, Sha256};
use std::io;

struct Release {
    version: &'static str,
    archive: &'static str,
    executable: &'static str,
}
// 先頭が導入版、次が復旧版。以前の復旧版を使用中の環境でも更新前に起動できるようにする。
const RELEASES: [Release; 3] = [
    Release {
        version: "1.11.0",
        archive: "347e2f9f2a33eca08b60587e227ea9262772bf1f344708a9b7fc31f7d2bcb6ba",
        executable: "474ace3daec0a3cf4af2e29f5104154db325e7778d260ddb4721ea227db3c0ba",
    },
    Release {
        version: "1.10.0",
        archive: "9d3ab63c88f9974b74526b206592f50b2ef6e5858a5016d174a0234b28a6bd82",
        executable: "751cbf0ae60a3783a90c9490798cfdd79fa2e49fda1125ea8a87658af6a1b4f2",
    },
    Release {
        version: "1.9.0",
        archive: "fd0226bf0c1d11de33d7915d61fabc06f06c0549e9a5f2d4d936636a0293e842",
        executable: "eb1ea97d2c5c025f5fe3edbbefaa917007fcbe578b20e6def8fdd23a39715a3a",
    },
];

fn verify(path: &Path, expected: &str) -> Result<()> {
    private(path, false)?;
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "Pi の検証値が一致しません"
    );
    Ok(())
}

fn checked(root: &Path, release: &Release) -> Result<PathBuf> {
    let path = root.join(format!("pi-{}", release.version));
    verify(&path, release.executable)?;
    let metadata = path.with_added_extension("json");
    let content = format!(
        r#"{{"name":"@earendil-works/pi-coding-agent","version":"{}"}}"#,
        release.version
    );
    if !metadata.try_exists()? {
        write_new(&metadata, content.as_bytes(), 0o600)?;
    }
    private(&metadata, false)?;
    ensure!(
        fs::read_to_string(metadata)? == content,
        "版情報が一致しません"
    );
    Ok(path)
}

pub(super) fn current(root: &Path) -> Result<PathBuf> {
    let version = fs::read_to_string(root.join("active"))?;
    checked(
        root,
        RELEASES
            .iter()
            .find(|r| r.version == version)
            .context("未対応の版です")?,
    )
}

pub(super) fn activate(root: &Path, rollback: bool) -> Result<()> {
    let release = &RELEASES[usize::from(rollback)];
    let path = root.join(format!("pi-{}", release.version));
    if !path.try_exists()? {
        let archive = root.join(format!("{}.tar.gz", unique()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&archive)?;
        ensure!(
            Command::new("gh")
                .env_remove("BW_SESSION")
                .args([
                    "release",
                    "download",
                    &format!("v{}", release.version),
                    "--repo",
                    "earendil-works/pi",
                    "-p",
                    "pi-linux-x64.tar.gz",
                    "-O",
                    "-"
                ])
                .stdout(file)
                .status()?
                .success(),
            "取得に失敗しました"
        );
        verify(&archive, release.archive)?;
        let temp = root.join(unique());
        let out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&temp)?;
        ensure!(
            Command::new("/usr/bin/tar")
                .env_clear()
                .env("PATH", "/usr/bin")
                .arg("-xOzf")
                .arg(archive)
                .arg("pi/pi")
                .stdout(out)
                .status()?
                .success(),
            "展開に失敗しました"
        );
        verify(&temp, release.executable)?;
        fs::rename(temp, &path)?;
    }
    let binary = checked(root, release)?;
    let output = sandbox::base()?
        .arg("--ro-bind")
        .arg(binary.with_added_extension("json"))
        .args(["/opt/package.json", "--ro-bind"])
        .arg(binary)
        .args(["/opt/pi", "/opt/pi", "--version"])
        .output()?;
    ensure!(
        output.status.success() && output.stdout.trim_ascii() == release.version.as_bytes(),
        "起動検査に失敗しました"
    );
    let active = root.join("active");
    if fs::read_to_string(&active).ok().as_deref() != Some(release.version) {
        let tmp = root.join(unique());
        write_new(&tmp, release.version.as_bytes(), 0o600)?;
        fs::rename(tmp, active)?;
    }
    println!("Pi {}", release.version);
    Ok(())
}

#[cfg(test)]
#[test]
fn corrupted_candidate_keeps_active_version() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for rollback in [false, true] {
        let root = tmp
            .path()
            .join(if rollback { "rollback" } else { "install" });
        fs::create_dir(&root)?;
        let active = root.join("active");
        let previous = RELEASES[usize::from(!rollback)].version;
        let candidate = RELEASES[usize::from(rollback)].version;
        write_new(&active, previous.as_bytes(), 0o600)?;
        write_new(&root.join(format!("pi-{candidate}")), b"invalid", 0o700)?;
        assert!(activate(&root, rollback).is_err());
        assert_eq!(fs::read_to_string(active)?, previous);
    }
    Ok(())
}
