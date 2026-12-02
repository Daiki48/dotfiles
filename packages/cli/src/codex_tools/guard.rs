//! helperが共有する検証関数（秘密情報・AI署名・本文file・Git identity・
//! 信頼済みhelper・gh実行環境）。shellの判定は`agent_guard`が担う。

use std::ffi::CStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use crate::codex_tools::{process, trust};

const MAX_BODY_FILE_BYTES: u64 = 256 * 1024;
const MAX_GIT_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const BODY_SNAPSHOT_MAX_RETAINED: usize = 128;
const GH_SNAPSHOT_DIR_PREFIX: &str = ".codex-hook-gh-";
const GH_SNAPSHOT_TTL: Duration = Duration::from_secs(5 * 60);
const SYSTEM_GIT: &str = "/usr/bin/git";
const SYSTEM_PATH: &str = "/usr/bin:/bin";

static BODY_SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

const SENSITIVE_NAMES: &[&str] = &[
    ".env",
    "auth.json",
    "credentials.json",
    ".credentials.json",
    "id_rsa",
    "id_ed25519",
];
const SENSITIVE_SUFFIXES: &[&str] = &[".pem", ".p12", ".pfx", ".jks", ".keystore"];

fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

pub(crate) fn dangerous_local_git_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "include.path"
        || key.starts_with("includeif.")
        || key == "core.sshcommand"
        || key == "core.gitproxy"
        || key == "core.fsmonitor"
        || key == "core.askpass"
        || key == "core.pager"
        || key == "gpg.program"
        || key.starts_with("gpg.") && key.ends_with(".program")
        || key == "diff.external"
        || key.starts_with("credential.") && key.ends_with(".helper")
        || key == "submodule.recurse"
        || key == "fetch.recursesubmodules"
        || key == "push.recursesubmodules"
        || key == "http.proxy"
        || key == "http.sslcainfo"
        || key == "http.sslverify"
        || key.starts_with("http.")
            && (key.ends_with(".proxy")
                || key.ends_with(".extraheader")
                || key.ends_with(".proxycommand")
                || key.ends_with(".sslcainfo")
                || key.ends_with(".sslverify"))
        || key.starts_with("pager.")
        || key.starts_with("filter.")
            && (key.ends_with(".process")
                || key.ends_with(".clean")
                || key.ends_with(".smudge")
                || key.ends_with(".required"))
        || key.starts_with("diff.") && (key.ends_with(".command") || key.ends_with(".textconv"))
        || key.starts_with("merge.") && key.ends_with(".driver")
        || key.starts_with("remote.")
            && (key.ends_with(".proxy")
                || key.ends_with(".uploadpack")
                || key.ends_with(".receivepack")
                || key.ends_with(".pushurl"))
        || key.starts_with("url.")
            && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"))
        || key.starts_with("protocol.") && key.ends_with(".allow")
        || key == "interactive.difffilter"
        || key == "gc.recentobjectshook"
        || key == "core.alternaterefscommand"
}

fn isolate_git_environment(command: &mut Command) {
    process::clear_environment(command);
    command.envs(std::env::vars_os().filter(|(key, _)| {
        let key = key.to_string_lossy();
        !key.starts_with("GIT_")
            && !key.starts_with("GH_")
            && key != "GITHUB_TOKEN"
            && key != "GITHUB_ENTERPRISE_TOKEN"
            && key != "SSH_ASKPASS"
            && !key.eq_ignore_ascii_case("HTTP_PROXY")
            && !key.eq_ignore_ascii_case("HTTPS_PROXY")
            && !key.eq_ignore_ascii_case("ALL_PROXY")
            && !key.eq_ignore_ascii_case("NO_PROXY")
            && !key.eq_ignore_ascii_case("SSL_CERT_FILE")
            && !key.eq_ignore_ascii_case("SSL_CERT_DIR")
    }));
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PATH", SYSTEM_PATH);
}

fn local_git_config_is_safe(cwd: &str) -> bool {
    let Ok(git) = trust::trusted_system_binary(SYSTEM_GIT, "Git") else {
        return false;
    };
    let mut command = Command::new(git);
    command.current_dir(cwd).args([
        "config",
        "--local",
        "--null",
        "--name-only",
        "--get-regexp",
        ".*",
    ]);
    isolate_git_environment(&mut command);
    let Ok(output) = process::run_with_limit(
        &mut command,
        GIT_COMMAND_TIMEOUT,
        MAX_MANIFEST_BYTES as usize,
    ) else {
        return false;
    };
    if !output.status.success() && output.status.code() != Some(1) {
        return false;
    }
    String::from_utf8(output.stdout).is_ok_and(|keys| {
        !keys
            .split('\0')
            .filter(|key| !key.is_empty())
            .any(dangerous_local_git_key)
    })
}

fn run_git(cwd: &str, args: &[&str]) -> Option<String> {
    if cwd.is_empty() || !local_git_config_is_safe(cwd) {
        return None;
    }
    let git = trust::trusted_system_binary(SYSTEM_GIT, "Git").ok()?;
    let mut command = Command::new(git);
    command
        .args([
            "--no-pager",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "diff.external=",
        ])
        .args(args)
        .current_dir(cwd);
    isolate_git_environment(&mut command);
    let output =
        process::run_with_limit(&mut command, GIT_COMMAND_TIMEOUT, MAX_GIT_OUTPUT_BYTES).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

pub(crate) struct GuardGhSandbox {
    path: PathBuf,
}

impl GuardGhSandbox {
    #[cfg(unix)]
    pub(crate) fn create() -> Option<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let root = fs::canonicalize("/tmp").ok()?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        cleanup_gh_snapshots(&root, timestamp).ok()?;
        let mut path = None;
        for _ in 0..32 {
            let counter = BODY_SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = root.join(format!(
                "{GH_SNAPSHOT_DIR_PREFIX}{}-{timestamp}-{counter}",
                std::process::id()
            ));
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => {
                    path = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        let sandbox = Self { path: path? };

        let account_home = unsafe {
            let entry = libc::getpwuid(libc::getuid());
            if entry.is_null() {
                None
            } else {
                CStr::from_ptr((*entry).pw_dir)
                    .to_str()
                    .ok()
                    .map(PathBuf::from)
            }
        }?;
        let source = account_home.join(".config/gh/hosts.yml");
        if source.exists() {
            let mut options = fs::OpenOptions::new();
            options
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            let mut source_file = options.open(source).ok()?;
            let metadata = source_file.metadata().ok()?;
            if !metadata.is_file()
                || metadata.uid() != unsafe { libc::getuid() }
                || metadata.mode() & 0o077 != 0
                || metadata.len() > MAX_MANIFEST_BYTES
            {
                return None;
            }
            let mut contents = Vec::with_capacity(metadata.len() as usize);
            source_file.read_to_end(&mut contents).ok()?;
            if contents.len() as u64 != metadata.len() {
                return None;
            }
            let destination = sandbox.path.join("hosts.yml");
            let mut destination_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(destination)
                .ok()?;
            destination_file.write_all(&contents).ok()?;
            destination_file.sync_all().ok()?;
        }
        sync_body_snapshot_directory(&sandbox.path).ok()?;
        Some(sandbox)
    }

    #[cfg(not(unix))]
    pub(crate) fn create() -> Option<Self> {
        None
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn configure_command(&self, command: &mut Command) {
        process::clear_environment(command);
        // HOME未設定時にGitHub CLIのdevice-idがcwdへ生成されるのを防ぐ。
        command
            .env("HOME", &self.path)
            .env("XDG_STATE_HOME", &self.path)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_HOST", "github.com")
            .env("GH_CONFIG_DIR", &self.path)
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("PATH", SYSTEM_PATH);
    }
}

impl Drop for GuardGhSandbox {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o700));
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn gh_snapshot_timestamp(name: &str) -> Option<u128> {
    let suffix = name.strip_prefix(GH_SNAPSHOT_DIR_PREFIX)?;
    let mut parts = suffix.split('-');
    let pid = parts.next()?;
    let timestamp = parts.next()?;
    let counter = parts.next()?;
    if parts.next().is_some()
        || pid.is_empty()
        || counter.is_empty()
        || !pid.bytes().all(|byte| byte.is_ascii_digit())
        || !counter.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    timestamp.parse().ok()
}

#[cfg(unix)]
fn remove_expired_gh_snapshot(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)
        .map_err(|_| "expired GH snapshotを検査できません".to_string())?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("expired GH snapshotを安全に検査できません".into());
    }
    let entries = fs::read_dir(path)
        .map_err(|_| "expired GH snapshotを検査できません".to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "expired GH snapshotを検査できません".to_string())?;
    if entries.len() > 3
        || entries.iter().any(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some("hosts.yml" | "config.yml" | "gh")
            )
        })
    {
        return Err("expired GH snapshotの構造が不正です".into());
    }
    let mut files = Vec::new();
    let mut state_directory = None;
    for entry in &entries {
        if entry.file_name() == "gh" {
            let state = entry.path();
            let metadata = fs::symlink_metadata(&state)
                .map_err(|_| "expired GH stateを検査できません".to_string())?;
            if !metadata.is_dir()
                || metadata.file_type().is_symlink()
                || metadata.uid() != unsafe { libc::getuid() }
                || metadata.mode() & 0o022 != 0
            {
                return Err("expired GH state directoryが安全ではありません".into());
            }
            let children = fs::read_dir(&state)
                .map_err(|_| "expired GH stateを検査できません".to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "expired GH stateを検査できません".to_string())?;
            if children.len() > 1 || children.iter().any(|v| v.file_name() != "device-id") {
                return Err("expired GH stateの構造が不正です".into());
            }
            files.extend(children.iter().map(|v| v.path()));
            state_directory = Some(state);
        } else {
            files.push(entry.path());
        }
    }
    for path in &files {
        let file = fs::symlink_metadata(path)
            .map_err(|_| "expired GH snapshotを検査できません".to_string())?;
        if !file.is_file()
            || file.file_type().is_symlink()
            || file.uid() != unsafe { libc::getuid() }
            || file.nlink() != 1
            || ![0o400, 0o600].contains(&(file.mode() & 0o777))
            || file.len() > MAX_MANIFEST_BYTES
        {
            return Err("expired GH snapshotを安全に検査できません".into());
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "expired GH snapshotを削除可能にできません".to_string())?;
    for path in files {
        fs::remove_file(path).map_err(|_| "expired GH snapshotを削除できません".to_string())?;
    }
    if let Some(state) = state_directory {
        fs::remove_dir(state).map_err(|_| "expired GH stateを削除できません".to_string())?;
    }
    fs::remove_dir(path).map_err(|_| "expired GH snapshotを削除できません".to_string())
}

#[cfg(unix)]
fn cleanup_gh_snapshots(root: &Path, now_nanos: u128) -> Result<(), String> {
    let mut retained = 0usize;
    let mut removed = false;
    for entry in fs::read_dir(root).map_err(|_| "GH snapshot rootを検査できません".to_string())?
    {
        let entry = entry.map_err(|_| "GH snapshot rootを検査できません".to_string())?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(timestamp) = gh_snapshot_timestamp(&name) else {
            continue;
        };
        if now_nanos.saturating_sub(timestamp) >= GH_SNAPSHOT_TTL.as_nanos()
            && remove_expired_gh_snapshot(&entry.path()).is_ok()
        {
            removed = true;
            continue;
        }
        retained = retained.saturating_add(1);
    }
    if removed {
        sync_body_snapshot_directory(root)?;
    }
    if retained >= BODY_SNAPSHOT_MAX_RETAINED {
        return Err("GH snapshotの保持上限に達しました".into());
    }
    Ok(())
}

fn github_repository_from_url(remote: &str) -> Option<String> {
    let mut url = remote.trim().trim_end_matches('/');
    let prefixes = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ];
    for prefix in prefixes {
        if let Some(rest) = url.strip_prefix(prefix) {
            url = rest;
            let repository = url.strip_suffix(".git").unwrap_or(url);
            let mut parts = repository.split('/');
            let owner = parts.next()?;
            let name = parts.next()?;
            if parts.next().is_none()
                && !owner.is_empty()
                && !name.is_empty()
                && owner.bytes().all(valid_repo_char)
                && name.bytes().all(valid_repo_char)
            {
                return Some(format!("{owner}/{name}"));
            }
        }
    }
    None
}

fn valid_repo_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"_.-".contains(&c)
}

fn origin_repository(cwd: &str) -> Option<String> {
    verified_origin(cwd).map(|(repository, _)| repository)
}

fn verified_origin(cwd: &str) -> Option<(String, String)> {
    let output = run_git(cwd, &["remote", "get-url", "origin"])?;
    let value = output.trim();
    if value.is_empty() || value.lines().count() != 1 {
        return None;
    }
    Some((github_repository_from_url(value)?, value.to_string()))
}

#[cfg(unix)]
fn account_home() -> Result<PathBuf, String> {
    // SAFETY: getpwuid returns process-account data owned by libc.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() {
            None
        } else {
            CStr::from_ptr((*entry).pw_dir)
                .to_str()
                .ok()
                .map(PathBuf::from)
        }
    }
    .ok_or_else(|| "account homeを確認できません".to_string())
}

#[cfg(not(unix))]
fn account_home() -> Result<PathBuf, String> {
    Err("account homeの信頼検証はUnixだけに対応しています".into())
}

fn global_git_value(key: &str) -> Result<Option<String>, String> {
    let git = trust::trusted_system_binary(SYSTEM_GIT, "Git")?;
    let mut command = Command::new(git);
    process::clear_environment(&mut command);
    command
        .env("HOME", account_home()?)
        .env("PATH", SYSTEM_PATH)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["config", "--global", "--null", "--get-all", key]);
    let output = process::run_with_limit(
        &mut command,
        GIT_COMMAND_TIMEOUT,
        MAX_MANIFEST_BYTES as usize,
    )
    .map_err(|_| "global Git identity設定を安全に取得できません".to_string())?;
    single_git_config_value(output, "global Git identity設定")
}

fn single_git_config_value(
    output: process::Output,
    description: &str,
) -> Result<Option<String>, String> {
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        return Ok(None);
    }
    if !output.status.success() || !output.stdout.ends_with(&[0]) {
        return Err(format!("{description}を安全に取得できません"));
    }
    let values = output.stdout[..output.stdout.len() - 1]
        .split(|byte| *byte == 0)
        .collect::<Vec<_>>();
    if values.len() != 1 {
        return Err(format!("{description}が重複しています"));
    }
    String::from_utf8(values[0].to_vec())
        .map(Some)
        .map_err(|_| format!("{description}がUTF-8ではありません"))
}

fn local_git_value(cwd: &str, key: &str) -> Result<Option<String>, String> {
    if !local_git_config_is_safe(cwd) {
        return Err("repository Git設定の安全性を確認できません".into());
    }
    let git = trust::trusted_system_binary(SYSTEM_GIT, "Git")?;
    let mut command = Command::new(git);
    command
        .args([
            "--no-pager",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "diff.external=",
            "config",
            "--local",
            "--null",
            "--get-all",
            key,
        ])
        .current_dir(cwd);
    isolate_git_environment(&mut command);
    let output = process::run_with_limit(
        &mut command,
        GIT_COMMAND_TIMEOUT,
        MAX_MANIFEST_BYTES as usize,
    )
    .map_err(|_| "repository Git identity設定を安全に取得できません".to_string())?;
    single_git_config_value(output, "repository Git identity設定")
}

pub(crate) fn effective_identity_value(cwd: &str, key: &str) -> Result<Option<String>, String> {
    match local_git_value(cwd, key)? {
        Some(value) => Ok(Some(value)),
        None => global_git_value(key),
    }
}

pub(crate) fn safe_identity_text(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|character| !character.is_control() && character != '\u{7f}')
}

fn uid_is_current(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid only reads the effective UID of the current process.
        metadata.uid() == unsafe { libc::geteuid() } as u32
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

pub(crate) fn contains_secret(value: &str) -> bool {
    let ascii_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let extended_word = |byte: u8| ascii_word(byte) || byte == b'-';
    has_prefixed_token(value, concat!("github", "_pat_"), 20, ascii_word)
        || [
            concat!("gh", "p_"),
            concat!("gh", "o_"),
            concat!("gh", "u_"),
            concat!("gh", "s_"),
            concat!("gh", "r_"),
        ]
        .iter()
        .any(|prefix| has_prefixed_token(value, prefix, 20, ascii_word))
        || has_prefixed_token(value, concat!("sk", "-"), 20, extended_word)
        || has_prefixed_token(value, concat!("AK", "IA"), 16, |byte| {
            byte.is_ascii_digit() || byte.is_ascii_uppercase()
        })
        || ["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"]
            .iter()
            .any(|prefix| {
                has_prefixed_token(value, prefix, 10, |byte| {
                    byte.is_ascii_alphanumeric() || byte == b'-'
                })
            })
        || has_prefixed_token(value, concat!("AI", "za"), 30, extended_word)
        || value.contains(concat!("-----BEGIN ", "PRIVATE KEY-----"))
        || value.contains(concat!("-----BEGIN RSA ", "PRIVATE KEY-----"))
        || value.contains(concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----"))
        || value.contains(concat!("-----BEGIN EC ", "PRIVATE KEY-----"))
}

fn has_prefixed_token(
    value: &str,
    prefix: &str,
    minimum_suffix: usize,
    allowed: impl Fn(u8) -> bool,
) -> bool {
    value.match_indices(prefix).any(|(index, _)| {
        value.as_bytes()[index + prefix.len()..]
            .iter()
            .copied()
            .take_while(|byte| allowed(*byte))
            .count()
            >= minimum_suffix
    })
}

pub(crate) fn ai_attribution(value: &str) -> bool {
    value.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        [
            "co-authored-by",
            "generated by",
            "generated-by",
            "signed-off-by",
        ]
        .iter()
        .any(|prefix| {
            lower.match_indices(prefix).any(|(start, _)| {
                let remainder = lower[start + prefix.len()..].trim_start();
                let Some(attribution) = remainder.strip_prefix(':') else {
                    return false;
                };
                contains_ai_identity(attribution.trim_start())
            })
        })
    })
}

fn contains_ai_identity(value: &str) -> bool {
    if ["codex", "openai", "chatgpt", "claude", "gemini", "copilot"]
        .iter()
        .any(|identity| value.contains(identity))
    {
        return true;
    }
    value.match_indices("ai").any(|(start, _)| {
        let prefix_boundary = value[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric() && character != '_');
        let end = start + 2;
        let suffix_boundary = value[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_alphanumeric() && character != '_');
        prefix_boundary && suffix_boundary
    })
}

fn sensitive_path(path: &str) -> bool {
    let name = basename(path).to_ascii_lowercase();
    SENSITIVE_NAMES.contains(&name.as_str())
        || SENSITIVE_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || (name.starts_with(".env.")
            && ![".env.example", ".env.sample", ".env.template"].contains(&name.as_str()))
}

pub(crate) fn body_content_reason(contents: &str, label: &str) -> Option<String> {
    if contains_secret(contents) {
        return Some(format!("{label}に秘密情報らしい値が含まれています"));
    }
    if ai_attribution(contents) {
        return Some(format!(
            "{label}にCodexまたはOpenAIのAI帰属が含まれています"
        ));
    }
    if contains_copilot_mention(contents) {
        return Some(format!("{label}に@copilot mentionを含めることはできません"));
    }
    None
}

#[cfg(target_os = "linux")]
fn opened_fd_path(file: &std::fs::File) -> Option<PathBuf> {
    let link = PathBuf::from("/proc/self/fd").join(file.as_raw_fd().to_string());
    let path = fs::read_link(link).ok()?;
    if path.to_string_lossy().ends_with(" (deleted)") {
        return None;
    }
    fs::canonicalize(path).ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn opened_fd_path(_file: &std::fs::File) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
pub(crate) fn safe_body_file_contents(path: &str, label: &str) -> Result<String, String> {
    if path == "-" {
        return Err(format!("{label}は検査可能なファイルで指定してください"));
    }
    let candidate = Path::new(path);
    let metadata = fs::symlink_metadata(candidate)
        .map_err(|_| format!("{label} fileを安全に検査できません"))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("{label} fileにsymlinkは使用できません"));
    }
    let resolved =
        fs::canonicalize(candidate).map_err(|_| format!("{label} fileを安全に検査できません"))?;
    let tmp =
        fs::canonicalize("/tmp").map_err(|_| format!("{label} fileを安全に検査できません"))?;
    let resolved_name = resolved
        .to_str()
        .ok_or_else(|| format!("{label} fileを安全に検査できません"))?;
    if !resolved.starts_with(&tmp) || sensitive_path(resolved_name) {
        return Err(format!("{label} fileを安全に検査できません"));
    }

    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(&resolved)
        .map_err(|_| format!("{label} fileを安全に検査できません"))?;
    let opened =
        opened_fd_path(&file).ok_or_else(|| format!("{label} fileを安全に検査できません"))?;
    if opened != resolved || !opened.starts_with(&tmp) {
        return Err(format!("{label} fileを安全に検査できません"));
    }
    let opened_metadata = file
        .metadata()
        .map_err(|_| format!("{label} fileを安全に検査できません"))?;
    if !opened_metadata.is_file()
        || !uid_is_current(&opened_metadata)
        || opened_metadata.len() > MAX_BODY_FILE_BYTES
    {
        return Err(format!("{label} fileを安全に検査できません"));
    }
    let mut bytes = Vec::with_capacity(opened_metadata.len().min(64 * 1024) as usize);
    file.take(MAX_BODY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("{label} fileを安全に検査できません"))?;
    if bytes.len() as u64 > MAX_BODY_FILE_BYTES {
        return Err(format!("{label} fileを安全に検査できません"));
    }
    String::from_utf8(bytes).map_err(|_| format!("{label} fileを安全に検査できません"))
}

#[cfg(not(unix))]
pub(crate) fn safe_body_file_contents(_path: &str, label: &str) -> Result<String, String> {
    Err(format!("{label} fileを安全に検査できません"))
}

#[cfg(unix)]
fn sync_body_snapshot_directory(path: &Path) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options
        .open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "body-file snapshot directoryをdurableに保存できません".to_string())
}

#[cfg(not(unix))]
fn snapshot_body_file(_path: &str, label: &str) -> Result<PathBuf, String> {
    Err(format!("{label} fileを安全にsnapshot化できません"))
}

#[cfg(unix)]
fn trusted_helper_ancestor_owner(uid: u32) -> bool {
    uid == 0
        || uid == unsafe { libc::getuid() }
        || cfg!(target_os = "linux")
            && fs::read_to_string("/proc/sys/kernel/overflowuid")
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
                == Some(uid)
}

#[cfg(unix)]
pub(crate) fn trusted_installed_helper(name: &str) -> Result<String, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    if ![
        "codex-worktree",
        "codex-delivery",
        "codex-discussions",
        "codex-task",
        "codex-gasostudy-control-plane",
    ]
    .contains(&name)
    {
        return Err("helper名を確認できません".into());
    }
    // SAFETY: getpwuid returns process-account data owned by libc.
    let home = unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() {
            None
        } else {
            CStr::from_ptr((*entry).pw_dir)
                .to_str()
                .ok()
                .map(PathBuf::from)
        }
    }
    .ok_or_else(|| "account homeを確認できません".to_string())?;
    let helper = home.join(".local/bin").join(name);
    let mut component = PathBuf::new();
    for part in helper.parent().into_iter().flat_map(Path::components) {
        component.push(part.as_os_str());
        let metadata = fs::symlink_metadata(&component)
            .map_err(|_| "helperの祖先directoryを確認できません".to_string())?;
        let trusted_owner = trusted_helper_ancestor_owner(metadata.uid());
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || !trusted_owner
            || metadata.mode() & 0o022 != 0
        {
            return Err("helperの祖先directoryが安全ではありません".into());
        }
    }
    let current =
        std::env::current_exe().map_err(|_| "実行中hook binaryを確認できません".to_string())?;
    let open = |path: &Path| -> Result<(fs::File, u64), String> {
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = options
            .open(path)
            .map_err(|_| "helper binaryを安全に開けません".to_string())?;
        let metadata = file
            .metadata()
            .map_err(|_| "helper binaryを検査できません".to_string())?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::getuid() }
            || metadata.mode() & 0o022 != 0
            || metadata.mode() & 0o111 == 0
            || metadata.len() == 0
            || metadata.len() > 64 * 1024 * 1024
        {
            return Err("helper binaryのowner、mode、sizeが安全ではありません".into());
        }
        Ok((file, metadata.len()))
    };
    let (mut current_file, current_len) = open(&current)?;
    let (mut helper_file, helper_len) = open(&helper)?;
    if current_len != helper_len {
        return Err("helper binaryが実行中hookと一致しません".into());
    }
    let mut current_chunk = [0_u8; 64 * 1024];
    let mut helper_chunk = [0_u8; 64 * 1024];
    loop {
        let current_read = current_file
            .read(&mut current_chunk)
            .map_err(|_| "実行中hook binaryを読み取れません".to_string())?;
        let helper_read = helper_file
            .read(&mut helper_chunk)
            .map_err(|_| "helper binaryを読み取れません".to_string())?;
        if current_read != helper_read
            || current_chunk[..current_read] != helper_chunk[..helper_read]
        {
            return Err("helper binaryが実行中hookと一致しません".into());
        }
        if current_read == 0 {
            break;
        }
    }
    helper
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| "helper pathを確認できません".into())
}

#[cfg(not(unix))]
pub(crate) fn trusted_installed_helper(_name: &str) -> Result<String, String> {
    Err("helper binaryの信頼検証はUnixだけに対応しています".into())
}

fn contains_copilot_mention(value: &str) -> bool {
    const NEEDLE: &[u8] = b"@copilot";
    value
        .as_bytes()
        .windows(NEEDLE.len())
        .enumerate()
        .any(|(start, candidate)| {
            if !candidate.eq_ignore_ascii_case(NEEDLE) {
                return false;
            }
            let valid_prefix = start == 0
                || !value.as_bytes()[start - 1].is_ascii_alphanumeric()
                    && !b"_@".contains(&value.as_bytes()[start - 1]);
            let end = start + NEEDLE.len();
            let valid_suffix = value
                .get(end..)
                .and_then(|suffix| suffix.chars().next())
                .is_none_or(|character| !character.is_alphanumeric() && character != '_');
            valid_prefix && valid_suffix
        })
}

pub(crate) fn repository_reason(repository: &str, cwd: &str) -> Option<String> {
    if !repository.contains('/')
        || origin_repository(cwd).is_none_or(|origin| !origin.eq_ignore_ascii_case(repository))
    {
        Some("GitHub書き込み先がcurrent repositoryのoriginと一致しません".into())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_attribution_and_secrets_are_detected_without_false_positives() {
        assert!(ai_attribution(concat!(
            "fix\n\nCo-Authored-By: ",
            "Claude <noreply@example.com>"
        )));
        assert!(ai_attribution(concat!("Generated-By: ", "Gemini")));
        assert!(!ai_attribution("Co-Authored-By: Alice <alice@example.com>"));
        assert!(!ai_attribution("generated by the build script"));
        assert!(contains_secret(concat!(
            "token=",
            "gh",
            "p_",
            "aaaaaaaaaaaaaaaaaaaaaaaa"
        )));
        assert!(contains_secret(concat!(
            "-----BEGIN OPENSSH ",
            "PRIVATE KEY-----"
        )));
        assert!(!contains_secret("ghp_short and sk-tiny are not tokens"));
    }

    #[test]
    fn repository_config_execution_and_transport_keys_fail_closed() {
        for key in [
            "include.path",
            "core.sshCommand",
            "core.fsmonitor",
            "gpg.program",
            "gpg.ssh.program",
            "credential.helper",
            "credential.https://github.com/owner/repo.helper",
            "submodule.recurse",
            "fetch.recurseSubmodules",
            "push.recurseSubmodules",
            "http.example.proxy",
            "http.https://github.com/.sslVerify",
            "http.https://github.com/.extraHeader",
            "url.safe.insteadOf",
            "remote.origin.pushurl",
            "protocol.ext.allow",
            "filter.lfs.process",
            "diff.external",
            "merge.custom.driver",
        ] {
            assert!(dangerous_local_git_key(key), "{key}");
        }
        assert!(!dangerous_local_git_key("remote.origin.url"));
        assert!(!dangerous_local_git_key("user.name"));
        assert!(github_repository_from_url("http://github.com/owner/repo").is_none());
        assert_eq!(
            github_repository_from_url("https://github.com/owner/repo.git"),
            Some("owner/repo".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn gh_state_stays_private_and_expired_state_is_safely_collected() {
        use std::os::unix::fs::symlink;
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("codex-gh-state-{suffix}"));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let cwd = root.join("repository");
        let private = root.join("private");
        fs::create_dir(&cwd).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
        let sandbox = GuardGhSandbox {
            path: private.clone(),
        };
        let mut command = Command::new("/bin/sh");
        command.current_dir(&cwd)
            .env("HOME", &cwd).env("XDG_STATE_HOME", &cwd)
            .env("GH_TOKEN", "fixture")
            .args(["-c", "mkdir -p \"$XDG_STATE_HOME/gh\"; umask 077; printf fixture > \"$XDG_STATE_HOME/gh/device-id\""]);
        sandbox.configure_command(&mut command);
        assert!(
            !command
                .get_envs()
                .any(|(key, value)| key == "GH_TOKEN" && value.is_some())
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "HOME" && value == Some(private.as_os_str()))
        );
        assert!(command.status().unwrap().success());
        assert_eq!(fs::read_dir(&cwd).unwrap().count(), 0);
        assert!(private.join("gh/device-id").is_file());
        remove_expired_gh_snapshot(&private).unwrap();
        assert!(!private.exists());

        for unsafe_kind in [
            "symlink-directory",
            "symlink-file",
            "unknown-file",
            "hardlink-file",
        ] {
            fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
            let outside = root.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let state = private.join("gh");
            if unsafe_kind == "symlink-directory" {
                symlink(&outside, &state).unwrap();
            } else {
                fs::create_dir(&state).unwrap();
                let source = outside.join("keep");
                fs::write(&source, "保持").unwrap();
                fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
                match unsafe_kind {
                    "symlink-file" => symlink(&source, state.join("device-id")).unwrap(),
                    "hardlink-file" => fs::hard_link(&source, state.join("device-id")).unwrap(),
                    _ => fs::write(state.join("unknown"), "保持").unwrap(),
                }
            }
            assert!(
                remove_expired_gh_snapshot(&private).is_err(),
                "{unsafe_kind}"
            );
            assert!(private.exists());
            assert!(outside.exists());
            fs::remove_dir_all(&private).unwrap();
        }
        drop(sandbox);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn gh_snapshot_gc_removes_migrated_snapshots_at_the_retention_limit() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("codex-guard-gh-gc-{suffix}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .expect("create GH GC fixture root");

        for counter in 0..BODY_SNAPSHOT_MAX_RETAINED {
            let snapshot = root.join(format!("{GH_SNAPSHOT_DIR_PREFIX}1-1-{counter}"));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&snapshot)
                .expect("create expired GH snapshot");
            for (name, contents) in [
                ("hosts.yml", b"github.com:\n".as_slice()),
                ("config.yml", b"version: 1\n".as_slice()),
            ] {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(snapshot.join(name))
                    .expect("create migrated GH snapshot file");
                file.write_all(contents)
                    .expect("write migrated GH snapshot file");
            }
        }
        let malformed = root.join(format!("{GH_SNAPSHOT_DIR_PREFIX}2-1-0"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&malformed)
            .expect("create malformed GH snapshot");
        let mut unexpected = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(malformed.join("unexpected.yml"))
            .expect("create unexpected GH snapshot file");
        unexpected
            .write_all(b"unmanaged\n")
            .expect("write unexpected GH snapshot file");

        cleanup_gh_snapshots(&root, GH_SNAPSHOT_TTL.as_nanos() + 2)
            .expect("clean migrated GH snapshots at the retention limit");
        assert_eq!(
            fs::read_dir(&root)
                .expect("read GH GC fixture root")
                .filter_map(Result::ok)
                .count(),
            1
        );
        assert!(
            malformed.exists(),
            "unknown snapshot contents must fail closed"
        );

        fs::remove_file(malformed.join("unexpected.yml"))
            .expect("remove unexpected GH snapshot file");
        fs::remove_dir(&malformed).expect("remove malformed GH snapshot");
        fs::remove_dir(&root).expect("remove GH GC fixture root");
    }

    #[cfg(unix)]
    #[test]
    fn helper_trust_accepts_the_runtime_root_owner_representation() {
        use std::os::unix::fs::MetadataExt;

        let root = fs::symlink_metadata("/").expect("inspect runtime root");
        assert!(trusted_helper_ancestor_owner(root.uid()));
    }
}
