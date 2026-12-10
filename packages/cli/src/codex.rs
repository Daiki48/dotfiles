use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{
    ffi::{CStr, CString, OsStr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{MetadataExt, PermissionsExt},
};
use toml_edit::{DocumentMut, InlineTable, Item, Key, Table, Value, value};

use crate::codex_tools::{process, worktree};
const CODEX_FILES: &[(&str, &str)] = &[
    (".codex/AGENTS.md", ".codex/AGENTS.md"),
    (".codex/rules/default.rules", ".codex/rules/default.rules"),
    (".config/clean-disk.json", ".config/clean-disk.json"),
];
const MANAGED_HOOK_DESTINATION: &str = ".codex/hooks/block-git-write";
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManagedInstallMode {
    PreserveSource,
    OwnerExecutable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManagedTransactionKind {
    Install,
    Migrate,
    LegacyUpdate,
    Update,
}

#[derive(Debug, Eq, PartialEq)]
struct ManagedTransaction {
    kind: ManagedTransactionKind,
    previous_hash: Option<String>,
    target_hash: String,
}

const MANAGED_BINARY_DESTINATIONS: &[&str] = &[
    MANAGED_HOOK_DESTINATION,
    ".local/bin/codex-worktree",
    ".local/bin/codex-delivery",
    ".local/bin/codex-discussions",
    ".local/bin/codex-task",
    ".local/bin/codex-trash",
    ".local/bin/codex-gasostudy-control-plane",
    ".local/bin/runner-storage-cleanup",
];
const MANAGED_HOOK_STATE_SUFFIX: &str = ".managed.sha256";
const MANAGED_TRANSACTION_SUFFIX: &str = ".managed.pending";
const GUARDRAIL_OPERATION_LOCK_NAME: &str = ".codex-rust-guardrails.lock";
const SETUP_TRANSACTION_NAME: &str = ".rust-guardrails-setup.pending";
const SETUP_TRANSACTION_CONTENTS: &str = "v1\nrust-guardrails\n";
const REFRESH_TRANSACTION_CONTENTS: &str = "v1\nrust-guardrails-refresh\n";

// These are the exact SHA-256 values of
// `origin/main:.codex/helpers/codex-{worktree,delivery}` from the last Python
// installer.  They are intentionally allowlisted:
// a regular file without managed state must never be adopted merely because
// its name or mode looks familiar.
const LEGACY_CODEX_WORKTREE_SHA256: &str =
    "fd18804aff104ea79efd7ab76497ad008e93b8f6c8d88b78704c05141e4ce6c4";
const LEGACY_CODEX_DELIVERY_SHA256: &str =
    "1ff878b7e0d50f6ece82c13a55dcdc53193df738bba4f9cc41cbee0367162b47";
const LEGACY_PYTHON_HOOKS: &[(&str, &str)] = &[
    (
        "block_git_write.py",
        "087e4b7cf0fd2cc227a8bcf694874849657a1ae34dc786a85de65c2891cff115",
    ),
    (
        "prevent_irreversible_git.py",
        "f5c94e69e1e704ed21b46a28fcec30f80c36bd82c5115d6fb6a2e4a6b54e6e37",
    ),
];

// Skill とcustom agentは標準パスへディレクトリごと配置する。
// 個別項目の追加時にCLI側の列挙を更新せずに済む。
const CODEX_DIRS: &[(&str, &str)] = &[
    (".agents/skills", ".agents/skills"),
    (".codex/agents", ".codex/agents"),
];

// CODEX_HOMEが別配置でも、Codexが実際に探索する共有設定を揃える。
const ACTIVE_CODEX_LINKS: &[(&str, &str)] = &[
    (".codex/AGENTS.md", "AGENTS.md"),
    (".codex/rules/default.rules", "rules/default.rules"),
    (".codex/agents", "agents"),
];

// config.tomlはproject trustやhook trustなどの端末固有値を保持するため、
// symlinkせず、共有するtop-level keyとagents keyだけをsetup時に移行する。
const CODEX_CONFIG_TEMPLATE: &str = ".codex/config.base.toml";
const MANAGED_CONFIG_KEYS: &[&str] = &[
    "model",
    "model_reasoning_effort",
    "plan_mode_reasoning_effort",
    "approval_policy",
    "approvals_reviewer",
    "default_permissions",
    "commit_attribution",
];
const RETIRED_CONFIG_KEYS: &[&str] = &["sandbox_mode", "sandbox_workspace_write"];
const RETIRED_SANDBOX_TABLE: &str = "[sandbox_workspace_write]";
const MANAGED_PERMISSION_PROFILE: &str = "codex-autonomous";
const MANAGED_PERMISSION_PROFILE_HEADER: &str = "[permissions.codex-autonomous]";
const MANAGED_FEATURE_KEYS: &[&str] = &["hooks", "goals"];
const LEGACY_MANAGED_ROLLOUT_BUDGET_KEYS: &[&str] = &[
    "rollout_budget.enabled",
    "rollout_budget.limit_tokens",
    "rollout_budget.reminder_interval_tokens",
    "rollout_budget.reminder_at_remaining_tokens",
    "rollout_budget.prefill_token_weight",
    "rollout_budget.sampling_token_weight",
];
const MANAGED_ROLLOUT_BUDGET_KEYS: &[&str] = &[
    "enabled",
    "limit_tokens",
    "reminder_interval_tokens",
    "reminder_at_remaining_tokens",
    "prefill_token_weight",
    "sampling_token_weight",
];
const MANAGED_AGENT_KEYS: &[&str] = &[
    "enabled",
    "max_concurrent_threads_per_session",
    "default_subagent_model",
    "default_subagent_reasoning_effort",
];
const MANAGED_HOOK_COMMAND: &str = "command = '\"$HOME/.codex/hooks/block-git-write\"'";
#[cfg(test)]
const MANAGED_STOP_HOOK_COMMAND: &str =
    "command = '\"$HOME/.codex/hooks/block-git-write\" --completion-stop'";
const PYTHON_MANAGED_HOOK_COMMAND: &str =
    "command = 'python3 \"$HOME/.codex/hooks/block_git_write.py\"'";
const RETIRED_HOOK_COMMAND: &str =
    "command = 'python3 \"$HOME/.codex/hooks/prevent_irreversible_git.py\"'";
const MANAGED_HOOK_CONFIG: &str = r#"[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = '"$HOME/.codex/hooks/block-git-write"'
timeout = 10
statusMessage = "Git/GitHub操作を確認中""#;
const MANAGED_STOP_HOOK_CONFIG: &str = r#"[[hooks.Stop]]

[[hooks.Stop.hooks]]
type = "command"
command = '"$HOME/.codex/hooks/block-git-write" --completion-stop'
timeout = 10
statusMessage = "セッション完了を記録中""#;
const PRE_TOOL_USE_HEADER: &str = "[[hooks.PreToolUse]]";
const PRE_TOOL_USE_HOOK_HEADER: &str = "[[hooks.PreToolUse.hooks]]";
const CARGO_RELATIVE_PATH: &str = ".cargo/bin/cargo";
const CODEX_RELATIVE_PATH: &str = ".local/bin/codex";
const RUSTUP_RELATIVE_PATH: &str = ".cargo/bin/rustup";
const SYSTEM_BUILD_PATH: &str = "/usr/bin";
const TOOL_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const RELEASE_BUILD_TIMEOUT: Duration = Duration::from_secs(600);

fn preflight_task_path(home: &Path, paths: &OsStr) -> Result<()> {
    let expected = home.join(".local/bin");
    for directory in std::env::split_paths(paths) {
        if directory == expected {
            return Ok(());
        }
        // 確認なしで許可しているhelperを、別のcommandに横取りさせない。
        for name in ["codex-task", "codex-trash"] {
            if fs::symlink_metadata(directory.join(name)).is_ok() {
                anyhow::bail!("PATH上の別の{name}がmanaged helperより優先されています");
            }
        }
    }
    anyhow::bail!("managed helper directoryをPATHへ追加してください");
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid only reads the identity of this process.
    unsafe { libc::getuid() }
}

#[cfg(unix)]
fn trusted_user_owner(metadata: &fs::Metadata) -> bool {
    metadata.uid() == current_uid()
}

fn trusted_directory_metadata(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        (metadata.uid() == current_uid() || metadata.uid() == 0) && metadata.mode() & 0o022 == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn validate_trusted_path_components(path: &Path, allow_final_symlink: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    let account_home = account_home_dir()?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)
            .with_context(|| format!("Failed to inspect trusted path {}", current.display()))?;
        let is_final = current == path;
        if metadata.file_type().is_symlink() {
            if !is_final || !allow_final_symlink {
                anyhow::bail!(
                    "Trusted path has an unexpected symlink: {}",
                    current.display()
                );
            }
            #[cfg(unix)]
            if !trusted_user_owner(&metadata) {
                anyhow::bail!(
                    "Trusted symlink is not owned by the current user: {}",
                    current.display()
                );
            }
            continue;
        }
        if !is_final {
            let trusted = trusted_directory_metadata(&metadata);
            #[cfg(target_os = "linux")]
            let trusted = trusted || trusted_account_ancestor(&current, &account_home, &metadata);
            if !trusted {
                anyhow::bail!(
                    "Trusted path component is not private: {}",
                    current.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn namespace_root_is_unmapped(uid_map: &str) -> bool {
    // 外側のUID 0は入れ子namespaceの利用者自身にもなるため、現在のnamespace側の列を見る。
    let mappings = uid_map
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(str::parse::<u32>)
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .collect::<std::result::Result<Vec<_>, _>>();
    mappings.is_ok_and(|mappings| {
        !mappings.is_empty()
            && mappings
                .iter()
                .all(|mapping| mapping.len() == 3 && mapping[2] > 0 && mapping[0] != 0)
    })
}

#[cfg(target_os = "linux")]
fn trusted_account_ancestor(path: &Path, home: &Path, metadata: &fs::Metadata) -> bool {
    // namespace越しのroot表示は、検証済みaccount homeの厳格な祖先だけで扱う。
    // home内のpackageや実行fileをoverflow UID所有として信用する範囲には広げない。
    path != home
        && home.starts_with(path)
        && metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && metadata.mode() & 0o022 == 0
        && fs::read_to_string("/proc/self/uid_map")
            .is_ok_and(|map| namespace_root_is_unmapped(&map))
        && fs::read_to_string("/proc/sys/kernel/overflowuid")
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            == Some(metadata.uid())
}

fn trusted_user_executable(home: &Path, relative: &str, name: &str) -> Result<PathBuf> {
    let path = home.join(relative);
    validate_absolute_path(
        path.parent()
            .with_context(|| format!("{name} executable has no parent directory"))?,
    )?;
    validate_trusted_path_components(&path, true)?;
    let canonical = fs::canonicalize(&path)
        .with_context(|| format!("Failed to resolve {name} symlink target {}", path.display()))?;
    validate_resolved_user_executable(home, &canonical, name)?;
    Ok(path)
}

fn validate_resolved_user_executable(home: &Path, canonical: &Path, name: &str) -> Result<()> {
    if !canonical.starts_with(home) {
        anyhow::bail!(
            "{name} executable escapes the current account home: {}",
            canonical.display()
        );
    }
    validate_trusted_path_components(canonical, false)?;
    let metadata = fs::symlink_metadata(canonical)
        .with_context(|| format!("Failed to inspect resolved {name} {}", canonical.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        anyhow::bail!("{name} is not a regular file: {}", canonical.display());
    }
    #[cfg(unix)]
    if !trusted_user_owner(&metadata)
        || metadata.mode() & 0o022 != 0
        || metadata.mode() & 0o111 == 0
    {
        anyhow::bail!("{name} has unsafe owner or mode: {}", canonical.display());
    }
    Ok(())
}

pub(crate) fn codex_binary_path(home: &Path) -> Result<PathBuf> {
    trusted_user_executable(home, CODEX_RELATIVE_PATH, "Codex CLI")
}

/// home配下に利用者が導入したエージェントCLI（Claude Code・Antigravity）の実行fileを検証する。
pub(crate) fn agent_binary_path(home: &Path, relative: &str, name: &str) -> Result<PathBuf> {
    trusted_user_executable(home, relative, name)
}

fn codex_check(path: &Path) -> Result<()> {
    println!("\nCodex CLI version:");
    let mut command = Command::new(path);
    process::clear_environment(&mut command);
    command.env("PATH", SYSTEM_BUILD_PATH).arg("--version");
    let output = process::run(&mut command, TOOL_CHECK_TIMEOUT)
        .with_context(|| format!("Failed to execute trusted Codex CLI {}", path.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "Codex CLI precondition failed (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    print!("{}", String::from_utf8_lossy(&output.stdout));
    Ok(())
}

fn trusted_rustc_path(home: &Path) -> Result<PathBuf> {
    let rustup = trusted_user_executable(home, RUSTUP_RELATIVE_PATH, "Rustup")?;
    let mut command = Command::new(rustup);
    process::clear_environment(&mut command);
    command
        .env("HOME", home)
        .env("PATH", SYSTEM_BUILD_PATH)
        .args(["which", "rustc"]);
    let output = process::run(&mut command, TOOL_CHECK_TIMEOUT)
        .context("Failed to resolve the trusted Rust compiler")?;
    if !output.status.success() {
        anyhow::bail!(
            "Rustup could not resolve rustc (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let output = std::str::from_utf8(&output.stdout)
        .context("Rustup returned a non-UTF-8 rustc path")?
        .trim();
    if output.is_empty() || output.lines().count() != 1 {
        anyhow::bail!("Rustup returned an invalid rustc path");
    }
    let rustc = fs::canonicalize(output)
        .with_context(|| format!("Failed to resolve Rust compiler {output}"))?;
    validate_resolved_user_executable(home, &rustc, "Rustc")?;
    Ok(rustc)
}

fn contains_legacy_profile_config(contents: &str) -> bool {
    contents.lines().any(|line| {
        let trimmed = line.trim_start();
        let is_profile_selector = trimmed
            .strip_prefix("profile")
            .is_some_and(|rest| rest.trim_start().starts_with('='));
        let is_profile_table =
            trimmed.starts_with("[profiles.") || trimmed.starts_with("[profiles]");

        !trimmed.starts_with('#') && (is_profile_selector || is_profile_table)
    })
}

fn copy_file_exclusive(source: &Path, destination: &Path) -> Result<()> {
    let permissions = fs::metadata(source)
        .with_context(|| format!("Failed to inspect permissions for {}", source.display()))?
        .permissions();
    copy_file_exclusive_with_permissions(source, destination, permissions)
}

fn copy_file_exclusive_with_permissions(
    source: &Path,
    destination: &Path,
    permissions: fs::Permissions,
) -> Result<()> {
    let mut input =
        fs::File::open(source).with_context(|| format!("Failed to open {}", source.display()))?;
    let mut contents = Vec::new();
    input
        .read_to_end(&mut contents)
        .with_context(|| format!("Failed to read {}", source.display()))?;
    write_file_exclusive_bytes(destination, &contents, permissions)
}

fn write_file_exclusive(
    destination: &Path,
    contents: &str,
    permissions: fs::Permissions,
) -> Result<()> {
    write_file_exclusive_bytes(destination, contents.as_bytes(), permissions)
}

fn write_file_exclusive_bytes(
    destination: &Path,
    contents: &[u8],
    permissions: fs::Permissions,
) -> Result<()> {
    #[cfg(unix)]
    return write_file_exclusive_at(destination, contents, &permissions);

    #[cfg(not(unix))]
    {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut output = options
            .open(destination)
            .with_context(|| format!("Failed to create {}", destination.display()))?;
        output
            .write_all(contents.as_bytes())
            .with_context(|| format!("Failed to write {}", destination.display()))?;
        fs::set_permissions(destination, permissions)
            .with_context(|| format!("Failed to set permissions on {}", destination.display()))?;
        output
            .sync_all()
            .with_context(|| format!("Failed to sync {}", destination.display()))?;
        Ok(())
    }
}

fn verify_managed_symlink(expected: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(destination)
        .with_context(|| format!("Failed to inspect managed path {}", destination.display()))?;
    if !metadata.file_type().is_symlink() {
        anyhow::bail!(
            "Managed path {} must be a symlink to {}",
            destination.display(),
            expected.display()
        );
    }
    let expected = fs::canonicalize(expected)
        .with_context(|| format!("Failed to resolve managed source {}", expected.display()))?;
    let actual = fs::canonicalize(destination).with_context(|| {
        format!(
            "Failed to resolve managed symlink {}",
            destination.display()
        )
    })?;
    if actual != expected {
        anyhow::bail!(
            "Managed symlink {} points to {}, expected {}",
            destination.display(),
            actual.display(),
            expected.display()
        );
    }
    Ok(())
}

fn verify_shared_symlink(expected: &Path, destination: &Path) -> Result<()> {
    verify_managed_symlink(expected, destination)?;
    let expected = fs::canonicalize(expected)
        .with_context(|| format!("Failed to resolve managed source {}", expected.display()))?;
    let actual = fs::read_link(destination)
        .with_context(|| format!("Failed to read managed symlink {}", destination.display()))?;
    if actual != expected {
        anyhow::bail!(
            "Managed symlink {} uses {}, expected the canonical target {}",
            destination.display(),
            actual.display(),
            expected.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink_exclusive(source: &Path, destination: &Path) -> Result<()> {
    let target = fs::read_link(source)
        .with_context(|| format!("Failed to read symlink {}", source.display()))?;
    let (parent, name) = open_anchored_parent(destination, true)?;
    let target = c_string(target.as_os_str(), "Archived symlink target")?;
    // SAFETY: target, parent, and name remain valid for this call.
    if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "Failed to archive symlink {} to {}",
                source.display(),
                destination.display()
            )
        });
    }
    sync_open_directory(&parent, destination)
}

#[cfg(not(unix))]
fn copy_symlink_exclusive(_source: &Path, _destination: &Path) -> Result<()> {
    anyhow::bail!("Codex config symlink migration is supported only on Unix")
}

#[cfg(unix)]
fn c_string(value: &OsStr, label: &str) -> Result<CString> {
    CString::new(value.as_bytes()).with_context(|| format!("{label} contains a NUL byte"))
}

#[cfg(unix)]
fn validate_open_directory(directory: &OwnedFd, label: &str) -> Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory is an open descriptor and stat points to writable storage.
    if unsafe { libc::fstat(directory.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to inspect {label}"));
    }
    // SAFETY: fstat succeeded and initialized stat.
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || stat.st_uid != current_uid()
        || stat.st_mode & 0o022 != 0
    {
        anyhow::bail!("{label} has an unsafe owner, mode, or file type");
    }
    Ok(())
}

#[cfg(unix)]
fn open_directory(path: &Path, label: &str) -> Result<OwnedFd> {
    let path = c_string(path.as_os_str(), label)?;
    // SAFETY: path is NUL terminated; returned descriptor is uniquely owned.
    let descriptor = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to open {label} without following symlinks"));
    }
    // SAFETY: open returned a new descriptor owned by this function.
    let directory = unsafe { OwnedFd::from_raw_fd(descriptor) };
    validate_open_directory(&directory, label)?;
    Ok(directory)
}

#[cfg(unix)]
fn open_or_create_directory_at(parent: &OwnedFd, name: &OsStr, label: &str) -> Result<OwnedFd> {
    let name = c_string(name, label)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: parent and name remain valid for this call.
    let mut descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if descriptor < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
        // SAFETY: parent and name remain valid; mkdirat is atomic relative to parent.
        let created = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if created != 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Failed to create {label}"));
        }
        // SAFETY: parent and name remain valid for this call.
        descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    }
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to open {label} without following symlinks"));
    }
    // SAFETY: openat returned a new descriptor owned by this function.
    let directory = unsafe { OwnedFd::from_raw_fd(descriptor) };
    validate_open_directory(&directory, label)?;
    Ok(directory)
}

#[cfg(unix)]
fn anchored_directory_stat(directory: &OwnedFd, label: &str) -> Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory is open and stat points to writable storage.
    if unsafe { libc::fstat(directory.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to inspect {label}"));
    }
    // SAFETY: fstat succeeded.
    Ok(unsafe { stat.assume_init() })
}

#[cfg(unix)]
fn validate_anchored_directory(directory: &OwnedFd, label: &str) -> Result<()> {
    let stat = anchored_directory_stat(directory, label)?;
    let trusted_system_owner = stat.st_uid == 0
        || cfg!(target_os = "linux")
            && fs::read_to_string("/proc/sys/kernel/overflowuid")
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
                == Some(stat.st_uid);
    let trusted_owner = trusted_system_owner || stat.st_uid == current_uid();
    let sticky_root = trusted_system_owner && stat.st_mode & libc::S_ISVTX != 0;
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || !trusted_owner
        || stat.st_mode & 0o022 != 0 && !sticky_root
    {
        anyhow::bail!("{label} has an unsafe owner, mode, or file type");
    }
    Ok(())
}

#[cfg(unix)]
fn open_anchored_root() -> Result<OwnedFd> {
    let root = c_string(OsStr::new("/"), "Filesystem root")?;
    // SAFETY: root is NUL terminated and the returned descriptor is owned here.
    let descriptor = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error()).context("Failed to open filesystem root");
    }
    // SAFETY: open returned a new descriptor.
    let root = unsafe { OwnedFd::from_raw_fd(descriptor) };
    validate_anchored_directory(&root, "filesystem root")?;
    Ok(root)
}

#[cfg(unix)]
fn open_anchored_child(
    parent: &OwnedFd,
    name: &OsStr,
    create: bool,
    label: &str,
) -> Result<OwnedFd> {
    let name = c_string(name, label)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: parent and name remain valid.
    let mut descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if descriptor < 0
        && create
        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound
    {
        let parent_stat = anchored_directory_stat(parent, "managed path parent")?;
        if parent_stat.st_uid != current_uid() {
            anyhow::bail!("Cannot create a managed directory below a non-user-owned parent");
        }
        // SAFETY: parent and name remain valid.
        let status = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if status != 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Failed to create {label}"));
        }
        // SAFETY: parent and name remain valid.
        descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    }
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to open {label} without following symlinks"));
    }
    // SAFETY: openat returned a new descriptor.
    let directory = unsafe { OwnedFd::from_raw_fd(descriptor) };
    validate_anchored_directory(&directory, label)?;
    Ok(directory)
}

#[cfg(unix)]
fn open_anchored_parent(path: &Path, create: bool) -> Result<(OwnedFd, CString)> {
    if !path.is_absolute() {
        anyhow::bail!("Managed mutation path must be absolute: {}", path.display());
    }
    let name = path
        .file_name()
        .context("Managed mutation path has no file name")?;
    let mut directory = open_anchored_root()?;
    let parent = path
        .parent()
        .context("Managed mutation path has no parent")?;
    for component in parent.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => {
                directory =
                    open_anchored_child(&directory, value, create, "managed mutation parent")?;
            }
            _ => anyhow::bail!(
                "Managed mutation path is not normalized: {}",
                path.display()
            ),
        }
    }
    Ok((directory, c_string(name, "Managed mutation file name")?))
}

#[cfg(unix)]
fn sync_open_directory(directory: &OwnedFd, path: &Path) -> Result<()> {
    // SAFETY: directory is an open directory descriptor.
    if unsafe { libc::fsync(directory.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to sync parent of {}", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn write_file_exclusive_at(
    path: &Path,
    contents: &[u8],
    permissions: &fs::Permissions,
) -> Result<()> {
    let (parent, name) = open_anchored_parent(path, true)?;
    // SAFETY: parent and name remain valid; a new descriptor is returned.
    let descriptor = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to create {}", path.display()));
    }
    // SAFETY: openat returned a new descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(descriptor) };
    let result = (|| {
        // SAFETY: owned is an open regular-file descriptor.
        if unsafe { libc::fchmod(owned.as_raw_fd(), permissions.mode()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Failed to set permissions on {}", path.display()));
        }
        let mut output = fs::File::from(owned);
        output
            .write_all(contents)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        output
            .sync_all()
            .with_context(|| format!("Failed to sync {}", path.display()))?;
        Ok(())
    })();
    if let Err(error) = result {
        // SAFETY: parent and name remain valid; failure cleanup is best effort.
        let _ = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
        return Err(error);
    }
    sync_open_directory(&parent, path)
}

#[cfg(unix)]
fn remove_file_anchored(path: &Path) -> Result<()> {
    let (parent, name) = open_anchored_parent(path, false)?;
    // SAFETY: parent and name remain valid.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to remove {}", path.display()));
    }
    sync_open_directory(&parent, path)
}

#[cfg(unix)]
fn rename_anchored(source: &Path, destination: &Path) -> Result<()> {
    let (source_parent, source_name) = open_anchored_parent(source, false)?;
    let (destination_parent, destination_name) = open_anchored_parent(destination, true)?;
    // SAFETY: both directory/name pairs remain valid.
    if unsafe {
        libc::renameat(
            source_parent.as_raw_fd(),
            source_name.as_ptr(),
            destination_parent.as_raw_fd(),
            destination_name.as_ptr(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "Failed to rename {} to {}",
                source.display(),
                destination.display()
            )
        });
    }
    sync_open_directory(&source_parent, source)?;
    if source_parent.as_raw_fd() != destination_parent.as_raw_fd() {
        sync_open_directory(&destination_parent, destination)?;
    }
    Ok(())
}

#[cfg(unix)]
fn hard_link_anchored(source: &Path, destination: &Path) -> Result<()> {
    let (source_parent, source_name) = open_anchored_parent(source, false)?;
    let (destination_parent, destination_name) = open_anchored_parent(destination, true)?;
    // SAFETY: both directory/name pairs remain valid; flags=0 does not follow source symlinks.
    if unsafe {
        libc::linkat(
            source_parent.as_raw_fd(),
            source_name.as_ptr(),
            destination_parent.as_raw_fd(),
            destination_name.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "Failed to link {} to {}",
                source.display(),
                destination.display()
            )
        });
    }
    sync_open_directory(&destination_parent, destination)
}

#[cfg(unix)]
fn set_file_permissions_anchored(path: &Path, permissions: &fs::Permissions) -> Result<()> {
    let (parent, name) = open_anchored_parent(path, false)?;
    // SAFETY: parent and name remain valid and a new descriptor is returned.
    let descriptor = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to open {}", path.display()));
    }
    // SAFETY: openat returned a new descriptor.
    let file = unsafe { OwnedFd::from_raw_fd(descriptor) };
    // SAFETY: file remains open for this call.
    if unsafe { libc::fchmod(file.as_raw_fd(), permissions.mode()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to set permissions on {}", path.display()));
    }
    Ok(())
}

fn remove_managed_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    return remove_file_anchored(path);
    #[cfg(not(unix))]
    return fs::remove_file(path).with_context(|| format!("Failed to remove {}", path.display()));
}

fn rename_managed_file(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(unix)]
    return rename_anchored(source, destination);
    #[cfg(not(unix))]
    return fs::rename(source, destination).with_context(|| {
        format!(
            "Failed to rename {} to {}",
            source.display(),
            destination.display()
        )
    });
}

fn hard_link_managed(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(unix)]
    return hard_link_anchored(source, destination);
    #[cfg(not(unix))]
    return fs::hard_link(source, destination).with_context(|| {
        format!(
            "Failed to link {} to {}",
            source.display(),
            destination.display()
        )
    });
}

#[cfg(unix)]
fn read_link_at(parent: &OwnedFd, name: &CStr, label: &str) -> Result<PathBuf> {
    let mut target = vec![0_u8; libc::PATH_MAX as usize + 1];
    // SAFETY: all pointers reference live storage and target has the advertised capacity.
    let length = unsafe {
        libc::readlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            target.as_mut_ptr().cast(),
            target.len(),
        )
    };
    if length < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to read {label}"));
    }
    let length = usize::try_from(length).context("Managed symlink length is invalid")?;
    if length == target.len() {
        anyhow::bail!("{label} target exceeds the safe path limit");
    }
    target.truncate(length);
    Ok(PathBuf::from(OsStr::from_bytes(&target)))
}

#[cfg(unix)]
fn ensure_shared_symlink(
    dotfiles_path: &Path,
    home: &Path,
    source: &str,
    destination: &str,
) -> Result<()> {
    let expected = fs::canonicalize(dotfiles_path.join(source))
        .with_context(|| format!("Failed to resolve managed source {source}"))?;
    let expected_c = c_string(expected.as_os_str(), "Managed symlink source")?;
    let destination_path = Path::new(destination);
    if destination_path.is_absolute()
        || destination_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        anyhow::bail!("Managed symlink destination must be a normalized relative path");
    }
    let components = destination_path
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    let (name, parents) = components
        .split_last()
        .context("Managed symlink destination has no file name")?;

    let mut directory = open_directory(home, "setup home directory")?;
    for component in parents {
        directory = open_or_create_directory_at(&directory, component, "managed symlink parent")?;
    }
    let name = c_string(name, "Managed symlink name")?;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: directory, name, and stat storage remain valid for this call.
    let status = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 {
        // SAFETY: fstatat succeeded and initialized stat.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFLNK
            || read_link_at(&directory, &name, "managed symlink")? != expected
        {
            anyhow::bail!("Managed destination is not the expected symlink: {destination}");
        }
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() != std::io::ErrorKind::NotFound {
        return Err(error).with_context(|| format!("Failed to inspect {destination}"));
    }
    // SAFETY: target, directory, and name remain valid for this call.
    if unsafe { libc::symlinkat(expected_c.as_ptr(), directory.as_raw_fd(), name.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to create managed symlink {destination}"));
    }
    if read_link_at(&directory, &name, "new managed symlink")? != expected {
        anyhow::bail!("Managed symlink changed during creation: {destination}");
    }
    // SAFETY: directory is an open directory descriptor.
    if unsafe { libc::fsync(directory.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to sync managed symlink {destination}"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_shared_symlink(
    _dotfiles_path: &Path,
    _home: &Path,
    _source: &str,
    _destination: &str,
) -> Result<()> {
    anyhow::bail!("Codex shared symlink installation is supported only on Unix")
}

fn preflight_shared_symlink(
    dotfiles_path: &Path,
    home: &Path,
    source: &str,
    destination: &str,
) -> Result<()> {
    let source_path = dotfiles_path.join(source);
    let source_metadata = fs::symlink_metadata(&source_path)
        .with_context(|| format!("Failed to inspect shared source {}", source_path.display()))?;
    if source_metadata.file_type().is_symlink() {
        anyhow::bail!(
            "Shared source must not be a symlink: {}",
            source_path.display()
        );
    }
    if !source_metadata.is_file() && !source_metadata.is_dir() {
        anyhow::bail!(
            "Shared source must be a regular file or directory: {}",
            source_path.display()
        );
    }

    let destination_path = home.join(destination);
    let destination_parent = destination_path
        .parent()
        .context("Shared destination has no parent directory")?;
    validate_absolute_path(destination_parent)?;
    reject_symlink_directory_components(destination_parent)?;
    match fs::symlink_metadata(&destination_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            verify_shared_symlink(&source_path, &destination_path)?;
        }
        Ok(_) => anyhow::bail!(
            "Shared destination is not the expected symlink: {}",
            destination_path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect shared destination {}",
                    destination_path.display()
                )
            });
        }
    }
    Ok(())
}

fn assignment_key_path(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let mut basic = false;
    let mut literal = false;
    let mut escaped = false;
    let equals = trimmed.char_indices().find_map(|(index, character)| {
        if basic {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                basic = false;
            }
            return None;
        }
        if literal {
            if character == '\'' {
                literal = false;
            }
            return None;
        }
        match character {
            '"' => basic = true,
            '\'' => literal = true,
            '=' => return Some(index),
            _ => {}
        }
        None
    })?;
    if basic || literal {
        return None;
    }
    let key = trimmed[..equals].trim();
    if key.is_empty() {
        return None;
    }
    let probe = format!("{key} = true\n").parse::<DocumentMut>().ok()?;
    let mut table = probe.as_table();
    let mut path = Vec::new();
    loop {
        if table.len() != 1 {
            return None;
        }
        let (key, item) = table.iter().next()?;
        path.push(key.to_owned());
        if item.is_value() {
            return Some(path);
        }
        let next = item.as_table()?;
        if !next.is_implicit() {
            return None;
        }
        table = next;
    }
}

fn is_assignment_for(line: &str, keys: &[&str]) -> bool {
    let Some(path) = assignment_key_path(line) else {
        return false;
    };
    keys.iter()
        .any(|key| path.iter().map(String::as_str).eq(key.split('.')))
}

fn table_header(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let header = trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before)
        .trim_end();
    header.starts_with('[').then_some(header)
}

#[derive(Clone, Copy)]
enum TomlMultilineString {
    Basic,
    Literal,
}

fn multiline_delimiter_at(line: &[u8], index: usize, kind: TomlMultilineString) -> bool {
    let quote = match kind {
        TomlMultilineString::Basic => b'"',
        TomlMultilineString::Literal => b'\'',
    };
    line.get(index..index + 3) == Some(&[quote, quote, quote])
}

fn basic_delimiter_is_escaped(line: &[u8], index: usize) -> bool {
    let backslashes = line[..index]
        .iter()
        .rev()
        .take_while(|byte| **byte == b'\\')
        .count();
    backslashes % 2 == 1
}

fn update_multiline_string_state(line: &str, state: &mut Option<TomlMultilineString>) {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(kind) = *state {
            while index < bytes.len() {
                if multiline_delimiter_at(bytes, index, kind)
                    && (!matches!(kind, TomlMultilineString::Basic)
                        || !basic_delimiter_is_escaped(bytes, index))
                {
                    *state = None;
                    index += 3;
                    break;
                }
                index += 1;
            }
            if state.is_some() {
                return;
            }
            continue;
        }

        match bytes[index] {
            b'#' => return,
            b'"' if multiline_delimiter_at(bytes, index, TomlMultilineString::Basic) => {
                *state = Some(TomlMultilineString::Basic);
                index += 3;
            }
            b'\'' if multiline_delimiter_at(bytes, index, TomlMultilineString::Literal) => {
                *state = Some(TomlMultilineString::Literal);
                index += 3;
            }
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index = (index + 2).min(bytes.len());
                    } else if bytes[index] == b'"' {
                        index += 1;
                        break;
                    } else {
                        index += 1;
                    }
                }
            }
            b'\'' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'\'' {
                    index += 1;
                }
                index = (index + 1).min(bytes.len());
            }
            _ => index += 1,
        }
    }
}

fn toml_syntax_line_flags(contents: &str) -> Vec<bool> {
    let mut state = None;
    contents
        .lines()
        .map(|line| {
            let is_syntax = state.is_none();
            update_multiline_string_state(line, &mut state);
            is_syntax
        })
        .collect()
}

fn managed_assignments(template: &str, section: Option<&str>, keys: &[&str]) -> Vec<String> {
    let mut current_section = None;
    template
        .lines()
        .filter_map(|line| {
            if let Some(header) = table_header(line) {
                current_section = Some(header);
                return None;
            }
            if current_section == section && is_assignment_for(line, keys) {
                Some(line.to_string())
            } else {
                None
            }
        })
        .collect()
}

fn is_managed_permission_profile_header(header: &str) -> bool {
    header == MANAGED_PERMISSION_PROFILE_HEADER
        || header
            .strip_prefix("[permissions.codex-autonomous.")
            .is_some_and(|rest| rest.ends_with(']'))
}

fn managed_permission_profile_sections(template: &str) -> Vec<String> {
    let mut in_managed_profile = false;
    template
        .lines()
        .filter_map(|line| {
            if let Some(header) = table_header(line) {
                in_managed_profile = is_managed_permission_profile_header(header);
            }
            in_managed_profile.then(|| line.to_string())
        })
        .collect()
}

fn remove_retired_managed_hook(existing: &str) -> String {
    let existing_lines = existing.lines().collect::<Vec<_>>();
    let syntax_lines = toml_syntax_line_flags(existing);
    let mut merged = Vec::new();
    let mut index = 0;
    while index < existing_lines.len() {
        if !syntax_lines[index] || table_header(existing_lines[index]) != Some(PRE_TOOL_USE_HEADER)
        {
            merged.push(existing_lines[index]);
            index += 1;
            continue;
        }

        let section_start = index;
        let section_end = existing_lines
            .iter()
            .enumerate()
            .skip(index + 1)
            .find_map(|(next, line)| {
                syntax_lines[next]
                    .then(|| table_header(line))
                    .flatten()
                    .is_some_and(|header| {
                        header == PRE_TOOL_USE_HEADER || header != PRE_TOOL_USE_HOOK_HEADER
                    })
                    .then_some(next)
            })
            .unwrap_or(existing_lines.len());
        let has_managed_hook = existing_lines[section_start..section_end]
            .iter()
            .enumerate()
            .any(|(offset, line)| {
                syntax_lines[section_start + offset] && is_retired_managed_hook_command(line.trim())
            });
        if !has_managed_hook {
            merged.extend_from_slice(&existing_lines[section_start..section_end]);
            index = section_end;
            continue;
        }

        let first_hook = (section_start + 1..section_end).find(|position| {
            syntax_lines[*position]
                && table_header(existing_lines[*position]) == Some(PRE_TOOL_USE_HOOK_HEADER)
        });
        let Some(first_hook) = first_hook else {
            index = section_end;
            continue;
        };
        let mut retained_hooks = Vec::new();
        let mut hook_start = first_hook;
        while hook_start < section_end {
            let hook_end = (hook_start + 1..section_end)
                .find(|position| {
                    syntax_lines[*position]
                        && table_header(existing_lines[*position]) == Some(PRE_TOOL_USE_HOOK_HEADER)
                })
                .unwrap_or(section_end);
            if !existing_lines[hook_start..hook_end]
                .iter()
                .enumerate()
                .any(|(offset, line)| {
                    syntax_lines[hook_start + offset]
                        && is_retired_managed_hook_command(line.trim())
                })
            {
                retained_hooks.extend_from_slice(&existing_lines[hook_start..hook_end]);
            }
            hook_start = hook_end;
        }
        if !retained_hooks.is_empty() {
            merged.extend_from_slice(&existing_lines[section_start..first_hook]);
            merged.extend(retained_hooks);
        }
        index = section_end;
    }
    format!("{}\n", merged.join("\n").trim_start_matches('\n'))
}

fn is_retired_managed_hook_command(line: &str) -> bool {
    line == RETIRED_HOOK_COMMAND || line == PYTHON_MANAGED_HOOK_COMMAND
}

fn table_from_inline(inline: &InlineTable) -> Table {
    let mut source = inline.clone();
    let keys = source
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect::<Vec<_>>();
    let mut table = Table::new();
    for key in keys {
        if let Some((formatted_key, value)) = source.remove_entry(&key) {
            table.insert_formatted(&formatted_key, Item::Value(value));
        }
    }

    let mut comments = String::new();
    for raw in [Some(inline.trailing()), inline.decor().suffix()]
        .into_iter()
        .flatten()
    {
        if let Some(raw) = raw.as_str() {
            comments.push_str(raw);
        }
    }
    if comments.contains('#') {
        table.decor_mut().set_suffix(comments);
    }
    table
}

fn append_comment_fragment(comments: &mut String, raw: Option<&str>) -> bool {
    let Some(raw) = raw.filter(|raw| raw.contains('#')) else {
        return false;
    };
    if !comments.ends_with('\n') {
        comments.push('\n');
    }
    comments.push_str(raw);
    if !comments.ends_with('\n') {
        comments.push('\n');
    }
    true
}

fn preserve_removed_entry_comments(table: &mut Table, key: &Key, item: &Item) -> bool {
    let mut comments = table
        .decor()
        .suffix()
        .and_then(|raw| raw.as_str())
        .unwrap_or_default()
        .to_owned();
    let mut preserved = false;
    preserved |= append_comment_fragment(
        &mut comments,
        key.leaf_decor().prefix().and_then(|raw| raw.as_str()),
    );
    preserved |= append_comment_fragment(
        &mut comments,
        key.leaf_decor().suffix().and_then(|raw| raw.as_str()),
    );
    if let Some(value) = item.as_value() {
        preserved |= append_comment_fragment(
            &mut comments,
            value.decor().prefix().and_then(|raw| raw.as_str()),
        );
        preserved |= append_comment_fragment(
            &mut comments,
            value.decor().suffix().and_then(|raw| raw.as_str()),
        );
    } else if let Some(removed_table) = item.as_table() {
        preserved |= append_comment_fragment(
            &mut comments,
            removed_table.decor().prefix().and_then(|raw| raw.as_str()),
        );
        preserved |= append_comment_fragment(
            &mut comments,
            removed_table.decor().suffix().and_then(|raw| raw.as_str()),
        );
    }
    if preserved {
        table.decor_mut().set_suffix(comments);
    }
    preserved
}

fn key_for_table_header(key: Key) -> Key {
    let prefix = key
        .leaf_decor()
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .filter(|prefix| prefix.contains('#'))
        .map(str::to_owned);
    let mut formatted = Key::new(key.get());
    if let Some(prefix) = prefix {
        formatted.leaf_decor_mut().set_prefix(prefix);
    }
    formatted
}

fn normalize_managed_root_and_agent_tables(existing: &str) -> String {
    let Ok(mut document) = existing.parse::<DocumentMut>() else {
        return existing.to_owned();
    };

    for key in ["profile"]
        .into_iter()
        .chain(MANAGED_CONFIG_KEYS.iter().copied())
    {
        if let Some((formatted_key, item)) = document.remove_entry(key) {
            preserve_removed_entry_comments(document.as_table_mut(), &formatted_key, &item);
        }
    }
    for key in RETIRED_CONFIG_KEYS {
        let _ = document.remove(key);
    }

    let Some((agents_key, agents_item)) = document.remove_entry("agents") else {
        return document.to_string();
    };
    let mut agents = if let Some(table) = agents_item.as_table() {
        table.clone()
    } else if let Some(inline) = agents_item.as_inline_table() {
        table_from_inline(inline)
    } else {
        document.insert_formatted(&agents_key, agents_item);
        return document.to_string();
    };
    agents.set_implicit(false);
    agents.set_dotted(false);
    for key in MANAGED_AGENT_KEYS {
        if let Some((formatted_key, item)) = agents.remove_entry(key) {
            preserve_removed_entry_comments(&mut agents, &formatted_key, &item);
        }
    }
    document.insert_formatted(&key_for_table_header(agents_key), Item::Table(agents));
    document.to_string()
}

fn normalize_inline_feature_tables(existing: &str) -> String {
    let Ok(mut document) = existing.parse::<DocumentMut>() else {
        return existing.to_owned();
    };
    let Some((features_key, features_item)) = document.remove_entry("features") else {
        return existing.to_owned();
    };
    let mut features = if let Some(table) = features_item.as_table() {
        table.clone()
    } else if let Some(inline) = features_item.as_inline_table() {
        table_from_inline(inline)
    } else {
        document.insert_formatted(&features_key, features_item);
        return existing.to_owned();
    };
    features.set_implicit(false);
    features.set_dotted(false);
    for key in MANAGED_FEATURE_KEYS {
        if let Some((formatted_key, item)) = features.remove_entry(key) {
            preserve_removed_entry_comments(&mut features, &formatted_key, &item);
        }
    }
    for key in LEGACY_MANAGED_ROLLOUT_BUDGET_KEYS {
        if let Some((formatted_key, item)) = features.remove_entry(key) {
            preserve_removed_entry_comments(&mut features, &formatted_key, &item);
        }
    }
    if let Some((rollout_budget_key, rollout_budget_item)) = features.remove_entry("rollout_budget")
    {
        let mut rollout_budget = if let Some(table) = rollout_budget_item.as_table() {
            table.clone()
        } else if let Some(inline) = rollout_budget_item.as_inline_table() {
            table_from_inline(inline)
        } else {
            features.insert_formatted(&rollout_budget_key, rollout_budget_item);
            document.insert_formatted(&key_for_table_header(features_key), Item::Table(features));
            return document.to_string();
        };
        rollout_budget.set_implicit(false);
        rollout_budget.set_dotted(false);
        for key in MANAGED_ROLLOUT_BUDGET_KEYS {
            if let Some((formatted_key, item)) = rollout_budget.remove_entry(key) {
                preserve_removed_entry_comments(&mut rollout_budget, &formatted_key, &item);
            }
        }
        features.insert_formatted(
            &key_for_table_header(rollout_budget_key),
            Item::Table(rollout_budget),
        );
    }
    document.insert_formatted(&key_for_table_header(features_key), Item::Table(features));
    document.to_string()
}

#[derive(Clone, Copy)]
enum ManagedFeatureValueKind {
    Boolean,
    PositiveInteger,
    PositiveIntegerArray,
    FiniteNonNegativeNumber,
}

#[derive(Clone, Copy)]
enum ManagedScalarValueKind {
    String,
    Boolean,
    PositiveInteger,
}

fn managed_root_value_kind(key: &str) -> Option<ManagedScalarValueKind> {
    match key {
        "model"
        | "model_reasoning_effort"
        | "plan_mode_reasoning_effort"
        | "approval_policy"
        | "approvals_reviewer"
        | "default_permissions"
        | "commit_attribution"
        | "profile"
        | "sandbox_mode" => Some(ManagedScalarValueKind::String),
        _ => None,
    }
}

fn managed_agent_value_kind(key: &str) -> Option<ManagedScalarValueKind> {
    match key {
        "enabled" => Some(ManagedScalarValueKind::Boolean),
        "max_concurrent_threads_per_session" => Some(ManagedScalarValueKind::PositiveInteger),
        "default_subagent_model" | "default_subagent_reasoning_effort" => {
            Some(ManagedScalarValueKind::String)
        }
        _ => None,
    }
}

fn validate_managed_scalar_value(
    setting: &str,
    value: &Value,
    expected: ManagedScalarValueKind,
) -> Result<()> {
    let valid = match expected {
        ManagedScalarValueKind::String => value.as_str().is_some(),
        ManagedScalarValueKind::Boolean => value.as_bool().is_some(),
        ManagedScalarValueKind::PositiveInteger => {
            value.as_integer().is_some_and(|number| number > 0)
        }
    };
    if !valid {
        anyhow::bail!("Managed Codex setting has an invalid type or value: {setting}");
    }
    Ok(())
}

fn validate_managed_root_and_agent_value_types(existing: &str) -> Result<()> {
    if existing.trim().is_empty() {
        return Ok(());
    }
    let document = existing
        .parse::<DocumentMut>()
        .context("Existing Codex config must be valid TOML before migrating managed settings")?;

    for key in MANAGED_CONFIG_KEYS
        .iter()
        .copied()
        .chain(["profile", "sandbox_mode"])
    {
        let Some(item) = document.get(key) else {
            continue;
        };
        let value = item
            .as_value()
            .with_context(|| format!("Managed Codex setting must be a TOML scalar: {key}"))?;
        let kind = managed_root_value_kind(key)
            .with_context(|| format!("Unknown managed Codex setting: {key}"))?;
        validate_managed_scalar_value(key, value, kind)?;
    }

    let Some(agents) = document.get("agents") else {
        return Ok(());
    };
    if let Some(table) = agents.as_table() {
        for key in MANAGED_AGENT_KEYS {
            let Some(item) = table.get(key) else {
                continue;
            };
            let value = item.as_value().with_context(|| {
                format!("Managed Codex agent setting must be a TOML scalar: agents.{key}")
            })?;
            let kind = managed_agent_value_kind(key)
                .with_context(|| format!("Unknown managed Codex agent setting: {key}"))?;
            validate_managed_scalar_value(&format!("agents.{key}"), value, kind)?;
        }
    } else if let Some(inline) = agents.as_inline_table() {
        for key in MANAGED_AGENT_KEYS {
            let Some(value) = inline.get(key) else {
                continue;
            };
            let kind = managed_agent_value_kind(key)
                .with_context(|| format!("Unknown managed Codex agent setting: {key}"))?;
            validate_managed_scalar_value(&format!("agents.{key}"), value, kind)?;
        }
    } else {
        anyhow::bail!("agents must be a TOML table");
    }
    Ok(())
}

fn rollout_budget_value_kind(key: &str) -> Option<ManagedFeatureValueKind> {
    match key {
        "enabled" => Some(ManagedFeatureValueKind::Boolean),
        "limit_tokens" | "reminder_interval_tokens" => {
            Some(ManagedFeatureValueKind::PositiveInteger)
        }
        "reminder_at_remaining_tokens" => Some(ManagedFeatureValueKind::PositiveIntegerArray),
        "prefill_token_weight" | "sampling_token_weight" => {
            Some(ManagedFeatureValueKind::FiniteNonNegativeNumber)
        }
        _ => None,
    }
}

fn validate_managed_feature_value(
    setting: &str,
    value: &Value,
    expected: ManagedFeatureValueKind,
) -> Result<()> {
    let valid = match expected {
        ManagedFeatureValueKind::Boolean => value.as_bool().is_some(),
        ManagedFeatureValueKind::PositiveInteger => {
            value.as_integer().is_some_and(|number| number > 0)
        }
        ManagedFeatureValueKind::PositiveIntegerArray => value.as_array().is_some_and(|values| {
            values
                .iter()
                .all(|value| value.as_integer().is_some_and(|number| number > 0))
        }),
        ManagedFeatureValueKind::FiniteNonNegativeNumber => {
            value.as_integer().is_some_and(|number| number >= 0)
                || value
                    .as_float()
                    .is_some_and(|number| number.is_finite() && number >= 0.0)
        }
    };
    if !valid {
        anyhow::bail!("Managed Codex feature setting has an invalid type or value: {setting}");
    }
    Ok(())
}

fn validate_managed_rollout_budget_item(setting: &str, item: &Item) -> Result<()> {
    let value = item.as_value().with_context(|| {
        format!("Managed rollout budget setting must be a TOML value: {setting}")
    })?;
    let kind = rollout_budget_value_kind(setting)
        .with_context(|| format!("Unknown managed rollout budget setting: {setting}"))?;
    validate_managed_feature_value(setting, value, kind)
}

fn validate_managed_rollout_budget_inline(inline: &InlineTable) -> Result<()> {
    for key in MANAGED_ROLLOUT_BUDGET_KEYS {
        if let Some(value) = inline.get(key) {
            let kind = rollout_budget_value_kind(key)
                .with_context(|| format!("Unknown managed rollout budget setting: {key}"))?;
            validate_managed_feature_value(key, value, kind)?;
        }
    }
    Ok(())
}

fn validate_managed_feature_value_types(existing: &str) -> Result<()> {
    if existing.trim().is_empty() {
        return Ok(());
    }
    let document = existing
        .parse::<DocumentMut>()
        .context("Existing Codex config must be valid TOML before migrating features")?;
    let Some(features) = document.get("features") else {
        return Ok(());
    };
    if let Some(table) = features.as_table() {
        for key in MANAGED_FEATURE_KEYS {
            if let Some(item) = table.get(key) {
                let value = item.as_value().with_context(|| {
                    format!("Managed feature setting must be a TOML value: {key}")
                })?;
                validate_managed_feature_value(key, value, ManagedFeatureValueKind::Boolean)?;
            }
        }
        for legacy_key in LEGACY_MANAGED_ROLLOUT_BUDGET_KEYS {
            if let Some(item) = table.get(legacy_key) {
                let key = legacy_key
                    .strip_prefix("rollout_budget.")
                    .context("Managed rollout budget key must have the expected prefix")?;
                validate_managed_rollout_budget_item(key, item)?;
            }
        }
        if let Some(rollout_budget) = table.get("rollout_budget") {
            if let Some(table) = rollout_budget.as_table() {
                for key in MANAGED_ROLLOUT_BUDGET_KEYS {
                    if let Some(item) = table.get(key) {
                        validate_managed_rollout_budget_item(key, item)?;
                    }
                }
            } else if let Some(inline) = rollout_budget.as_inline_table() {
                validate_managed_rollout_budget_inline(inline)?;
            } else {
                anyhow::bail!("features.rollout_budget must be a TOML table");
            }
        }
    } else if let Some(inline) = features.as_inline_table() {
        for key in MANAGED_FEATURE_KEYS {
            if let Some(value) = inline.get(key) {
                validate_managed_feature_value(key, value, ManagedFeatureValueKind::Boolean)?;
            }
        }
        for legacy_key in LEGACY_MANAGED_ROLLOUT_BUDGET_KEYS {
            if let Some(value) = inline.get(legacy_key) {
                let key = legacy_key
                    .strip_prefix("rollout_budget.")
                    .context("Managed rollout budget key must have the expected prefix")?;
                let kind = rollout_budget_value_kind(key)
                    .with_context(|| format!("Unknown managed rollout budget setting: {key}"))?;
                validate_managed_feature_value(key, value, kind)?;
            }
        }
        if let Some(rollout_budget) = inline.get("rollout_budget") {
            if let Some(rollout_budget) = rollout_budget.as_inline_table() {
                validate_managed_rollout_budget_inline(rollout_budget)?;
            } else {
                anyhow::bail!("features.rollout_budget must be a TOML table");
            }
        }
    } else {
        anyhow::bail!("features must be a TOML table");
    }
    Ok(())
}

fn merge_managed_config(template: &str, existing: &str) -> String {
    let managed = managed_assignments(template, None, MANAGED_CONFIG_KEYS).join("\n");
    let managed_features = managed_assignments(template, Some("[features]"), MANAGED_FEATURE_KEYS);
    let managed_rollout_budget = managed_assignments(
        template,
        Some("[features.rollout_budget]"),
        MANAGED_ROLLOUT_BUDGET_KEYS,
    );
    let managed_agents = managed_assignments(template, Some("[agents]"), MANAGED_AGENT_KEYS);
    let managed_permissions = managed_permission_profile_sections(template);

    let existing = normalize_managed_root_and_agent_tables(existing);
    let existing = normalize_inline_feature_tables(&existing);
    // Add the managed hook before rebuilding managed permission sections so a
    // config that did not already contain the hook reaches its stable section
    // order in a single migration.
    let existing = sync_managed_hook(template, &existing);
    let mut in_agents = false;
    let mut in_legacy_profile_table = false;
    let mut in_retired_sandbox_table = false;
    let mut in_managed_permission_profile = false;
    let mut in_features = false;
    let mut in_rollout_budget = false;
    let mut agents_found = false;
    let mut features_found = false;
    let mut rollout_budget_found = false;
    let mut preserved_lines = Vec::new();
    let syntax_lines = toml_syntax_line_flags(&existing);
    for (index, line) in existing.lines().enumerate() {
        let is_syntax = syntax_lines[index];
        let header = is_syntax.then(|| table_header(line)).flatten();
        if let Some(header) = header {
            in_legacy_profile_table = header == "[profiles]" || header.starts_with("[profiles.");
            in_retired_sandbox_table = header == RETIRED_SANDBOX_TABLE;
            in_managed_permission_profile = is_managed_permission_profile_header(header);
            in_features = header == "[features]";
            in_rollout_budget = header == "[features.rollout_budget]";
            in_agents = header == "[agents]";
            if in_features {
                features_found = true;
            }
            if in_rollout_budget {
                rollout_budget_found = true;
            }
            if in_agents {
                agents_found = true;
            }
        }
        if in_legacy_profile_table || in_retired_sandbox_table || in_managed_permission_profile {
            continue;
        }
        preserved_lines.push(line);
        if in_features && header == Some("[features]") {
            preserved_lines.extend(managed_features.iter().map(String::as_str));
        }
        if in_rollout_budget && header == Some("[features.rollout_budget]") {
            preserved_lines.extend(managed_rollout_budget.iter().map(String::as_str));
        }
        if in_agents && header == Some("[agents]") {
            preserved_lines.extend(managed_agents.iter().map(String::as_str));
        }
    }
    if !features_found && !managed_features.is_empty() {
        preserved_lines.push("");
        preserved_lines.push("[features]");
        preserved_lines.extend(managed_features.iter().map(String::as_str));
    }
    if !rollout_budget_found && !managed_rollout_budget.is_empty() {
        preserved_lines.push("");
        preserved_lines.push("[features.rollout_budget]");
        preserved_lines.extend(managed_rollout_budget.iter().map(String::as_str));
    }
    if !agents_found && !managed_agents.is_empty() {
        preserved_lines.push("");
        preserved_lines.push("[agents]");
        preserved_lines.extend(managed_agents.iter().map(String::as_str));
    }
    if !managed_permissions.is_empty() {
        if preserved_lines
            .last()
            .is_some_and(|line| !line.trim().is_empty())
        {
            preserved_lines.push("");
        }
        preserved_lines.extend(managed_permissions.iter().map(String::as_str));
    }
    let preserved = preserved_lines
        .join("\n")
        .trim_start_matches('\n')
        .to_string();

    if preserved.is_empty() {
        format!("{managed}\n")
    } else {
        format!("{managed}\n\n{preserved}\n")
    }
}

fn merge_managed_config_with_root(
    template: &str,
    existing: &str,
    managed_root: &Path,
    home: &Path,
) -> Result<String> {
    validate_managed_root_and_agent_value_types(existing)?;
    validate_managed_feature_value_types(existing)?;
    let legacy_roots = legacy_workspace_roots(existing, home)?;
    let profile_roots = managed_profile_workspace_roots(existing, home)?;
    let existing = remove_managed_permission_profile(existing)?;
    let merged = merge_managed_config(template, &existing);
    let merged = legacy_roots.iter().try_fold(merged, |contents, root| {
        ensure_permission_workspace_root(&contents, root)
    })?;
    let merged = profile_roots
        .iter()
        .try_fold(merged, |contents, (root, enabled)| {
            set_permission_workspace_root(&contents, root, *enabled)
        })?;
    ensure_managed_workspace_root(&merged, managed_root)
}

fn legacy_workspace_roots(contents: &str, home: &Path) -> Result<Vec<String>> {
    if contents.trim().is_empty() {
        return Ok(Vec::new());
    }
    let document = contents
        .parse::<DocumentMut>()
        .context("Existing Codex config must be valid TOML before migrating writable_roots")?;
    let Some(sandbox) = document.get("sandbox_workspace_write") else {
        return Ok(Vec::new());
    };
    let roots = if let Some(table) = sandbox.as_table() {
        table
            .get("writable_roots")
            .map(|roots| {
                roots
                    .as_array()
                    .context("sandbox_workspace_write.writable_roots must be an array")
            })
            .transpose()?
    } else if let Some(table) = sandbox.as_inline_table() {
        table
            .get("writable_roots")
            .map(|roots| {
                roots
                    .as_array()
                    .context("sandbox_workspace_write.writable_roots must be an array")
            })
            .transpose()?
    } else {
        anyhow::bail!("sandbox_workspace_write must be a table");
    };
    let Some(roots) = roots else {
        return Ok(Vec::new());
    };
    validate_absolute_path(home).context("Account home must be valid before migrating roots")?;
    let relative_base = std::env::current_dir()
        .context("Failed to resolve the current directory for legacy writable_roots")?;
    roots
        .iter()
        .map(|root| {
            let root = root
                .as_str()
                .context("sandbox_workspace_write.writable_roots must contain strings")?;
            normalize_workspace_root(root, home, &relative_base)
        })
        .collect()
}

fn managed_profile_workspace_roots(contents: &str, home: &Path) -> Result<Vec<(String, bool)>> {
    if contents.trim().is_empty() {
        return Ok(Vec::new());
    }
    let document = contents
        .parse::<DocumentMut>()
        .context("Existing Codex config must be valid TOML before preserving workspace_roots")?;
    let Some(permissions) = document.get("permissions") else {
        return Ok(Vec::new());
    };
    let roots = if let Some(permissions) = permissions.as_table() {
        let Some(profile) = permissions.get(MANAGED_PERMISSION_PROFILE) else {
            return Ok(Vec::new());
        };
        managed_workspace_roots_from_profile_item(profile)?
    } else if let Some(permissions) = permissions.as_inline_table() {
        let Some(profile) = permissions.get(MANAGED_PERMISSION_PROFILE) else {
            return Ok(Vec::new());
        };
        let profile = profile
            .as_inline_table()
            .context("managed permission profile must be a TOML table")?;
        managed_workspace_roots_from_inline_profile(profile)?
    } else {
        anyhow::bail!("permissions must be a TOML table");
    };
    normalize_managed_workspace_roots(roots, home)
}

fn normalize_managed_workspace_roots(
    roots: Vec<(String, bool)>,
    home: &Path,
) -> Result<Vec<(String, bool)>> {
    validate_absolute_path(home).context("Account home must be valid before migrating roots")?;
    let relative_base = std::env::current_dir()
        .context("Failed to resolve the current directory for managed workspace_roots")?;
    let mut normalized_roots = Vec::with_capacity(roots.len());
    for (root, enabled) in roots {
        let normalized = normalize_workspace_root(&root, home, &relative_base)?;
        if let Some((_, existing)) = normalized_roots
            .iter()
            .find(|(candidate, _)| candidate == &normalized)
        {
            if *existing != enabled {
                anyhow::bail!(
                    "managed permission workspace root has conflicting equivalent values: {root}"
                );
            }
            continue;
        }
        normalized_roots.push((normalized, enabled));
    }
    Ok(normalized_roots)
}

fn normalize_workspace_root(root: &str, home: &Path, relative_base: &Path) -> Result<String> {
    let path = if root == "~" {
        home.to_path_buf()
    } else if let Some(relative) = root.strip_prefix("~/") {
        home.join(relative)
    } else {
        let path = PathBuf::from(root);
        if path.is_absolute() {
            path
        } else {
            relative_base.join(path)
        }
    };
    let path = normalize_absolute_path(&canonical_or_absolute(&path)?);
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("Workspace root is not valid UTF-8: {root}"))
}

fn managed_workspace_roots_from_profile_item(profile: &Item) -> Result<Vec<(String, bool)>> {
    if let Some(profile) = profile.as_table() {
        let Some(roots) = profile.get("workspace_roots") else {
            return Ok(Vec::new());
        };
        if let Some(roots) = roots.as_table() {
            return boolean_workspace_roots_from_table(roots);
        }
        if let Some(roots) = roots.as_inline_table() {
            return boolean_workspace_roots_from_inline_table(roots);
        }
        anyhow::bail!("managed permission workspace_roots must be a TOML table");
    }
    if let Some(profile) = profile.as_inline_table() {
        return managed_workspace_roots_from_inline_profile(profile);
    }
    anyhow::bail!("managed permission profile must be a TOML table")
}

fn managed_workspace_roots_from_inline_profile(
    profile: &InlineTable,
) -> Result<Vec<(String, bool)>> {
    let Some(roots) = profile.get("workspace_roots") else {
        return Ok(Vec::new());
    };
    let roots = roots
        .as_inline_table()
        .context("managed permission workspace_roots must be a TOML table")?;
    boolean_workspace_roots_from_inline_table(roots)
}

fn boolean_workspace_roots_from_table(roots: &Table) -> Result<Vec<(String, bool)>> {
    roots
        .iter()
        .map(|(root, enabled)| {
            let enabled = enabled.as_bool().with_context(|| {
                format!("managed permission workspace root must be boolean: {root}")
            })?;
            Ok((root.to_string(), enabled))
        })
        .collect()
}

fn boolean_workspace_roots_from_inline_table(roots: &InlineTable) -> Result<Vec<(String, bool)>> {
    roots
        .iter()
        .map(|(root, enabled)| {
            let enabled = enabled.as_bool().with_context(|| {
                format!("managed permission workspace root must be boolean: {root}")
            })?;
            Ok((root.to_string(), enabled))
        })
        .collect()
}

fn remove_managed_permission_profile(contents: &str) -> Result<String> {
    if contents.trim().is_empty() {
        return Ok(contents.to_string());
    }
    let mut document = contents
        .parse::<DocumentMut>()
        .context("Existing Codex config must be valid TOML before normalizing permissions")?;
    let Some((permissions_key, permissions_item)) = document.remove_entry("permissions") else {
        return Ok(contents.to_string());
    };
    let root_has_comments = permissions_key
        .leaf_decor()
        .prefix()
        .and_then(|raw| raw.as_str())
        .is_some_and(|raw| raw.contains('#'))
        || permissions_item
            .as_value()
            .into_iter()
            .flat_map(|value| [value.decor().prefix(), value.decor().suffix()])
            .flatten()
            .filter_map(|raw| raw.as_str())
            .any(|raw| raw.contains('#'));
    let mut normalized = if let Some(permissions) = permissions_item.as_table() {
        permissions.clone()
    } else if let Some(permissions) = permissions_item.as_inline_table() {
        table_from_inline(permissions)
    } else {
        anyhow::bail!("permissions must be a TOML table");
    };
    let normalized_has_comments = [normalized.decor().prefix(), normalized.decor().suffix()]
        .into_iter()
        .flatten()
        .filter_map(|raw| raw.as_str())
        .any(|raw| raw.contains('#'));
    let removed_comments = normalized
        .remove_entry(MANAGED_PERMISSION_PROFILE)
        .is_some_and(|(key, item)| preserve_removed_entry_comments(&mut normalized, &key, &item));
    if !normalized.is_empty() {
        document.insert_formatted(
            &key_for_table_header(permissions_key),
            Item::Table(normalized),
        );
    } else if root_has_comments || normalized_has_comments || removed_comments {
        preserve_removed_entry_comments(
            document.as_table_mut(),
            &permissions_key,
            &Item::Table(normalized),
        );
    }
    let mut rendered = document.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

fn sync_managed_hook(template: &str, existing: &str) -> String {
    let cleaned = remove_retired_managed_hook(existing);
    let mut additions = Vec::new();
    if template.contains(MANAGED_HOOK_COMMAND)
        && !cleaned
            .lines()
            .any(|line| line.trim() == MANAGED_HOOK_COMMAND)
    {
        additions.push(MANAGED_HOOK_CONFIG);
    }
    if has_completion_stop_hook(template) && !has_completion_stop_hook(&cleaned) {
        additions.push(MANAGED_STOP_HOOK_CONFIG);
    }
    if additions.is_empty() {
        return cleaned;
    }
    format!("{}\n\n{}\n", cleaned.trim_end(), additions.join("\n\n"))
}

fn has_completion_stop_hook(contents: &str) -> bool {
    let Ok(document) = contents.parse::<DocumentMut>() else {
        return false;
    };
    document
        .get("hooks")
        .and_then(|hooks| hooks.get("Stop"))
        .and_then(Item::as_array_of_tables)
        .is_some_and(|groups| {
            groups.iter().any(|group| {
                group
                    .get("hooks")
                    .and_then(Item::as_array_of_tables)
                    .is_some_and(|hooks| {
                        hooks.iter().any(|hook| {
                            hook.get("type").and_then(Item::as_str) == Some("command")
                                && hook.get("command").and_then(Item::as_str)
                                    == Some(
                                        "\"$HOME/.codex/hooks/block-git-write\" --completion-stop",
                                    )
                        })
                    })
            })
        })
}

fn ensure_managed_workspace_root(contents: &str, managed_root: &Path) -> Result<String> {
    let root = managed_root.to_str().with_context(|| {
        format!(
            "Managed worktree root is not valid UTF-8: {}",
            managed_root.display()
        )
    })?;
    if !managed_root.is_absolute() {
        anyhow::bail!("Managed worktree root must be absolute: {root}");
    }
    ensure_permission_workspace_root(contents, root)
}

fn ensure_permission_workspace_root(contents: &str, root: &str) -> Result<String> {
    set_permission_workspace_root(contents, root, true)
}

fn set_permission_workspace_root(contents: &str, root: &str, enabled: bool) -> Result<String> {
    let mut document = contents
        .parse::<DocumentMut>()
        .context("Codex config must be valid TOML before adding a managed workspace root")?;
    let permissions = document
        .entry("permissions")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("permissions must be a TOML table")?;
    let profile = permissions
        .entry(MANAGED_PERMISSION_PROFILE)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("managed permission profile must be a TOML table")?;
    let roots = profile
        .entry("workspace_roots")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("managed permission workspace_roots must be a TOML table")?;
    if let Some(existing) = roots.get(root)
        && existing.as_bool() == Some(enabled)
    {
        return Ok(contents.to_string());
    }
    roots.insert(root, value(enabled));
    let mut rendered = document.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

fn backup_legacy_config(codex_dir: &Path) -> Result<()> {
    let config_path = codex_dir.join("config.toml");
    if !config_path.exists() {
        return Ok(());
    }

    let contents = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read {}", config_path.display()))?;
    if !contains_legacy_profile_config(&contents) {
        return Ok(());
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_nanos();
    let backup_path = codex_dir.join(format!("config.toml.bak.legacy.{timestamp}"));

    copy_file_exclusive(&config_path, &backup_path)?;
    println!(
        "\nLegacy Codex profile config detected. Backed up {} to {}; local settings will be preserved.",
        config_path.display(),
        backup_path.display()
    );

    Ok(())
}

fn write_file_temp(
    path: &Path,
    contents: impl AsRef<[u8]>,
    permissions: fs::Permissions,
) -> Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("managed-file");
    let temp_path = path.with_file_name(format!(
        ".{file_name}.tmp.automation.{}.{timestamp}",
        std::process::id()
    ));
    write_file_exclusive_bytes(&temp_path, contents.as_ref(), permissions)
        .with_context(|| format!("Failed to create temporary {}", temp_path.display()))?;
    Ok(temp_path)
}

fn replace_regular_file(
    path: &Path,
    contents: impl AsRef<[u8]>,
    permissions: fs::Permissions,
) -> Result<()> {
    let temp_path = write_file_temp(path, contents, permissions)?;
    if let Err(error) = rename_managed_file(&temp_path, path) {
        let _ = remove_managed_file(&temp_path);
        return Err(error).with_context(|| format!("Failed to update {}", path.display()));
    }
    Ok(())
}

fn sync_parent_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let (parent, _) = open_anchored_parent(path, false)?;
        sync_open_directory(&parent, path)?;
    }
    Ok(())
}

fn publish_regular_file_exclusive(
    path: &Path,
    contents: impl AsRef<[u8]>,
    permissions: fs::Permissions,
) -> Result<()> {
    let temp_path = write_file_temp(path, contents, permissions)?;
    if let Err(error) = hard_link_managed(&temp_path, path) {
        let _ = remove_managed_file(&temp_path);
        return Err(error).with_context(|| format!("Failed to publish {}", path.display()));
    }
    remove_managed_file(&temp_path)
        .with_context(|| format!("Failed to remove temporary {}", temp_path.display()))?;
    sync_parent_directory(path)
}

fn managed_hook_state_path(hook_path: &Path) -> PathBuf {
    let file_name = hook_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("block-git-write");
    hook_path.with_file_name(format!("{file_name}{MANAGED_HOOK_STATE_SUFFIX}"))
}

fn managed_transaction_path(destination: &Path) -> PathBuf {
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("managed-file");
    destination.with_file_name(format!("{file_name}{MANAGED_TRANSACTION_SUFFIX}"))
}

fn sha256(contents: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(contents.as_ref()))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn regular_file_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => anyhow::bail!(
            "Managed hook state {} must be a regular file",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Failed to inspect {}", path.display())),
    }
}

impl ManagedTransaction {
    fn serialize(&self) -> Result<String> {
        if !valid_sha256(&self.target_hash) {
            anyhow::bail!("Managed transaction target hash is invalid");
        }
        let (operation, previous) = match self.kind {
            ManagedTransactionKind::Install if self.previous_hash.is_none() => {
                ("install", "absent")
            }
            ManagedTransactionKind::Migrate if self.previous_hash.is_none() => {
                ("symlink", "symlink")
            }
            ManagedTransactionKind::LegacyUpdate | ManagedTransactionKind::Update => (
                if self.kind == ManagedTransactionKind::LegacyUpdate {
                    "legacy-update"
                } else {
                    "update"
                },
                self.previous_hash
                    .as_deref()
                    .filter(|hash| valid_sha256(hash))
                    .context("Managed update transaction requires a valid previous hash")?,
            ),
            _ => anyhow::bail!("Managed transaction has an unexpected previous hash"),
        };
        Ok(format!(
            "v1\n{operation}\n{previous}\n{}\n",
            self.target_hash
        ))
    }

    fn parse(contents: &str) -> Result<Self> {
        let lines = contents.lines().collect::<Vec<_>>();
        if lines.len() != 4 || lines[0] != "v1" || !valid_sha256(lines[3]) {
            anyhow::bail!("Invalid managed transaction journal");
        }
        let (kind, previous_hash) = match (lines[1], lines[2]) {
            ("install", "absent") => (ManagedTransactionKind::Install, None),
            ("symlink", "symlink") => (ManagedTransactionKind::Migrate, None),
            ("legacy-update", previous) if valid_sha256(previous) => (
                ManagedTransactionKind::LegacyUpdate,
                Some(previous.to_owned()),
            ),
            ("update", previous) if valid_sha256(previous) => {
                (ManagedTransactionKind::Update, Some(previous.to_owned()))
            }
            _ => anyhow::bail!("Invalid managed transaction operation"),
        };
        let transaction = Self {
            kind,
            previous_hash,
            target_hash: lines[3].to_owned(),
        };
        if transaction.serialize()? != contents {
            anyhow::bail!("Managed transaction journal is not canonical");
        }
        Ok(transaction)
    }
}

fn private_file_permissions(_fallback: &fs::Permissions) -> fs::Permissions {
    #[cfg(unix)]
    {
        fs::Permissions::from_mode(0o600)
    }
    #[cfg(not(unix))]
    {
        _fallback.clone()
    }
}

pub(crate) fn verify_current_user_regular_file(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if !metadata.file_type().is_file() {
        anyhow::bail!("Managed path must be a regular file: {}", path.display());
    }
    #[cfg(unix)]
    // SAFETY: getuid has no pointer arguments and only reads the process identity.
    if metadata.uid() != unsafe { libc::getuid() } {
        anyhow::bail!(
            "Managed path must be owned by the current user: {}",
            path.display()
        );
    }
    Ok(())
}

fn verify_legacy_helper_file(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    verify_current_user_regular_file(path, metadata)?;
    #[cfg(unix)]
    if metadata.mode() & 0o7777 != 0o755 {
        anyhow::bail!(
            "Legacy managed helper must have executable mode 0755: {}",
            path.display()
        );
    }
    Ok(())
}

fn legacy_hash_for_destination(relative_destination: &str) -> Option<&'static str> {
    match relative_destination {
        ".local/bin/codex-worktree" => Some(LEGACY_CODEX_WORKTREE_SHA256),
        ".local/bin/codex-delivery" => Some(LEGACY_CODEX_DELIVERY_SHA256),
        _ => None,
    }
}

fn read_managed_transaction(path: &Path) -> Result<Option<ManagedTransaction>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect transaction {}", path.display()));
        }
    };
    verify_current_user_regular_file(path, &metadata)?;
    #[cfg(unix)]
    if metadata.mode() & 0o077 != 0 {
        anyhow::bail!("Managed transaction must be private: {}", path.display());
    }
    if metadata.len() > 512 {
        anyhow::bail!("Managed transaction is too large: {}", path.display());
    }
    let contents = fs::read_to_string(path)
        .with_context(|| format!("Failed to read transaction {}", path.display()))?;
    ManagedTransaction::parse(&contents).map(Some)
}

fn begin_managed_transaction(
    path: &Path,
    transaction: &ManagedTransaction,
    fallback_permissions: &fs::Permissions,
) -> Result<()> {
    publish_regular_file_exclusive(
        path,
        &transaction.serialize()?,
        private_file_permissions(fallback_permissions),
    )
}

#[derive(Debug, Eq, PartialEq)]
enum ManagedDestinationState {
    Missing,
    Symlink,
    Regular(String),
}

fn inspect_managed_destination(path: &Path) -> Result<ManagedDestinationState> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ManagedDestinationState::Missing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        return Ok(ManagedDestinationState::Symlink);
    }
    verify_current_user_regular_file(path, &metadata)?;
    let contents = fs::read(path)
        .with_context(|| format!("Failed to read managed file {}", path.display()))?;
    Ok(ManagedDestinationState::Regular(sha256(&contents)))
}

fn inspect_managed_state(path: &Path) -> Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect managed state {}", path.display()));
        }
    };
    verify_current_user_regular_file(path, &metadata)?;
    let value = fs::read_to_string(path)
        .with_context(|| format!("Failed to read managed state {}", path.display()))?
        .trim()
        .to_owned();
    if !valid_sha256(&value) {
        anyhow::bail!("Managed state is invalid: {}", path.display());
    }
    Ok(Some(value))
}

fn preflight_managed_state(path: &Path) -> Result<Option<String>> {
    let state = inspect_managed_state(path)?;
    if state.is_some() {
        #[cfg(unix)]
        {
            let metadata = fs::symlink_metadata(path)
                .with_context(|| format!("Failed to inspect managed state {}", path.display()))?;
            if metadata.mode() & 0o077 != 0 {
                anyhow::bail!("Managed state is not private: {}", path.display());
            }
        }
    }
    Ok(state)
}

fn preflight_managed_binary_destination(
    source: &Path,
    destination: &Path,
    legacy_hash: Option<&str>,
) -> Result<()> {
    let source_contents = fs::read(source)
        .with_context(|| format!("Failed to read release binary {}", source.display()))?;
    let source_hash = sha256(&source_contents);
    validate_absolute_path(destination)?;
    let state_path = managed_hook_state_path(destination);
    let state = preflight_managed_state(&state_path)?;
    let transaction_path = managed_transaction_path(destination);
    let transaction = read_managed_transaction(&transaction_path)?;
    if let Some(transaction) = transaction.as_ref() {
        if transaction.target_hash != source_hash {
            anyhow::bail!(
                "Managed transaction target does not match release binary: {}",
                transaction_path.display()
            );
        }
        if transaction.kind == ManagedTransactionKind::LegacyUpdate
            && transaction.previous_hash.as_deref() != legacy_hash
        {
            anyhow::bail!(
                "Legacy managed transaction does not match the known helper: {}",
                transaction_path.display()
            );
        }
    }

    let destination_state = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            verify_managed_symlink(source, destination)?;
            ManagedDestinationState::Symlink
        }
        Ok(metadata) => {
            verify_current_user_regular_file(destination, &metadata)?;
            ManagedDestinationState::Regular(sha256(fs::read(destination).with_context(|| {
                format!(
                    "Failed to read managed destination {}",
                    destination.display()
                )
            })?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ManagedDestinationState::Missing
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect managed destination {}",
                    destination.display()
                )
            });
        }
    };

    match transaction.as_ref().map(|transaction| transaction.kind) {
        None => match (&destination_state, state.as_deref()) {
            (ManagedDestinationState::Missing, None) | (ManagedDestinationState::Symlink, None) => {
            }
            (ManagedDestinationState::Regular(hash), Some(recorded)) if hash == recorded => {}
            (ManagedDestinationState::Regular(hash), None)
                if legacy_hash.is_some_and(|expected| expected == hash) =>
            {
                let metadata = fs::symlink_metadata(destination).with_context(|| {
                    format!("Failed to inspect legacy helper {}", destination.display())
                })?;
                verify_legacy_helper_file(destination, &metadata)?;
            }
            _ => anyhow::bail!(
                "Managed destination has an invalid state before installation: {}",
                destination.display()
            ),
        },
        Some(ManagedTransactionKind::Install) => match (&destination_state, state.as_deref()) {
            (ManagedDestinationState::Missing, None) => {}
            (ManagedDestinationState::Regular(hash), None) if hash == &source_hash => {}
            (ManagedDestinationState::Regular(hash), Some(recorded))
                if hash == &source_hash && recorded == source_hash => {}
            _ => anyhow::bail!(
                "Managed install transaction has an invalid state: {}",
                destination.display()
            ),
        },
        Some(ManagedTransactionKind::Migrate) => match (&destination_state, state.as_deref()) {
            (ManagedDestinationState::Symlink, None) => {}
            (ManagedDestinationState::Regular(hash), None) if hash == &source_hash => {}
            (ManagedDestinationState::Regular(hash), Some(recorded))
                if hash == &source_hash && recorded == source_hash => {}
            _ => anyhow::bail!(
                "Managed migration transaction has an invalid state: {}",
                destination.display()
            ),
        },
        Some(ManagedTransactionKind::LegacyUpdate) => {
            let previous_hash = transaction
                .as_ref()
                .and_then(|transaction| transaction.previous_hash.as_deref())
                .context("Legacy managed transaction is missing previous hash")?;
            match (&destination_state, state.as_deref()) {
                (ManagedDestinationState::Regular(hash), None)
                    if hash == previous_hash || hash == &source_hash =>
                {
                    if hash == previous_hash {
                        let metadata = fs::symlink_metadata(destination).with_context(|| {
                            format!("Failed to inspect legacy helper {}", destination.display())
                        })?;
                        verify_legacy_helper_file(destination, &metadata)?;
                    }
                }
                (ManagedDestinationState::Regular(hash), Some(recorded))
                    if hash == &source_hash
                        && (recorded == previous_hash || recorded == source_hash) => {}
                _ => anyhow::bail!(
                    "Legacy managed transaction has an invalid state: {}",
                    destination.display()
                ),
            }
        }
        Some(ManagedTransactionKind::Update) => {
            let previous_hash = transaction
                .as_ref()
                .and_then(|transaction| transaction.previous_hash.as_deref())
                .context("Managed update transaction is missing previous hash")?;
            match (&destination_state, state.as_deref()) {
                (ManagedDestinationState::Regular(hash), Some(recorded))
                    if (hash == previous_hash && recorded == previous_hash)
                        || (hash == &source_hash
                            && (recorded == previous_hash || recorded == source_hash)) => {}
                _ => anyhow::bail!(
                    "Managed update transaction has an invalid state: {}",
                    destination.display()
                ),
            }
        }
    }
    Ok(())
}

fn preflight_managed_binary_destinations(source: &Path, home: &Path) -> Result<()> {
    for destination in MANAGED_BINARY_DESTINATIONS {
        preflight_managed_binary_destination(
            source,
            &home.join(destination),
            legacy_hash_for_destination(destination),
        )?;
    }
    Ok(())
}

fn preflight_managed_binary_paths(home: &Path) -> Result<()> {
    for relative in MANAGED_BINARY_DESTINATIONS {
        let destination = home.join(relative);
        validate_absolute_path(&destination)?;
        reject_symlink_directory_components(
            destination
                .parent()
                .context("Managed binary destination has no parent directory")?,
        )?;
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_symlink() =>
            {
                #[cfg(unix)]
                if !trusted_user_owner(&metadata) {
                    anyhow::bail!(
                        "Managed binary symlink is not owned by the current user: {}",
                        destination.display()
                    );
                }
            }
            Ok(metadata) => verify_current_user_regular_file(&destination, &metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to inspect managed binary {}", destination.display())
                });
            }
        }
        preflight_managed_state(&managed_hook_state_path(&destination))?;
        read_managed_transaction(&managed_transaction_path(&destination))?;
    }
    Ok(())
}

fn reject_symlink_directory_components(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                anyhow::bail!(
                    "Symlink directory component is not allowed: {}",
                    current.display()
                )
            }
            Ok(metadata) if !metadata.is_dir() => {
                anyhow::bail!(
                    "Managed path component is not a directory: {}",
                    current.display()
                )
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to inspect {}", current.display()));
            }
        }
    }
    Ok(())
}

fn installed_permissions(source: &fs::Permissions, mode: ManagedInstallMode) -> fs::Permissions {
    #[cfg(unix)]
    if mode == ManagedInstallMode::OwnerExecutable {
        return fs::Permissions::from_mode(0o700);
    }
    source.clone()
}

fn repair_managed_permissions(
    destination: &Path,
    expected: &fs::Permissions,
    mode: ManagedInstallMode,
) -> Result<bool> {
    if mode == ManagedInstallMode::PreserveSource {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        let current = fs::metadata(destination)
            .with_context(|| {
                format!(
                    "Failed to inspect permissions for {}",
                    destination.display()
                )
            })?
            .permissions();
        if current.mode() & 0o7777 != expected.mode() & 0o7777 {
            set_file_permissions_anchored(destination, expected).with_context(|| {
                format!("Failed to repair permissions on {}", destination.display())
            })?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn finish_managed_transaction(
    transaction_path: &Path,
    expected: &ManagedTransaction,
) -> Result<()> {
    if read_managed_transaction(transaction_path)?.as_ref() != Some(expected) {
        anyhow::bail!(
            "Managed transaction changed while resuming: {}",
            transaction_path.display()
        );
    }
    remove_managed_file(transaction_path).with_context(|| {
        format!(
            "Failed to complete managed transaction {}",
            transaction_path.display()
        )
    })?;
    sync_parent_directory(transaction_path)
}

#[allow(clippy::too_many_arguments)]
fn resume_owner_executable_transaction(
    source: &Path,
    source_contents: &[u8],
    source_hash: &str,
    destination: &Path,
    destination_permissions: &fs::Permissions,
    state_path: &Path,
    state_permissions: &fs::Permissions,
    transaction_path: &Path,
    transaction: &ManagedTransaction,
) -> Result<()> {
    if transaction.target_hash != source_hash {
        anyhow::bail!(
            "Managed transaction target does not match current source: {}",
            transaction_path.display()
        );
    }

    for _ in 0..4 {
        let destination_state = inspect_managed_destination(destination)?;
        let managed_state = inspect_managed_state(state_path)?;
        match transaction.kind {
            ManagedTransactionKind::Install => match (&destination_state, &managed_state) {
                (ManagedDestinationState::Missing, None) => {
                    publish_regular_file_exclusive(
                        destination,
                        source_contents,
                        destination_permissions.clone(),
                    )?;
                    continue;
                }
                (ManagedDestinationState::Regular(hash), None) if hash == source_hash => {
                    publish_regular_file_exclusive(
                        state_path,
                        source_hash,
                        state_permissions.clone(),
                    )?;
                    continue;
                }
                (ManagedDestinationState::Regular(hash), Some(state))
                    if hash == source_hash && state == source_hash => {}
                _ => anyhow::bail!(
                    "Managed install transaction reached an invalid state: {}",
                    destination.display()
                ),
            },
            ManagedTransactionKind::Migrate => match (&destination_state, &managed_state) {
                (ManagedDestinationState::Symlink, None) => {
                    verify_managed_symlink(source, destination)?;
                    replace_regular_file(
                        destination,
                        source_contents,
                        destination_permissions.clone(),
                    )?;
                    sync_parent_directory(destination)?;
                    continue;
                }
                (ManagedDestinationState::Regular(hash), None) if hash == source_hash => {
                    publish_regular_file_exclusive(
                        state_path,
                        source_hash,
                        state_permissions.clone(),
                    )?;
                    continue;
                }
                (ManagedDestinationState::Regular(hash), Some(state))
                    if hash == source_hash && state == source_hash => {}
                _ => anyhow::bail!(
                    "Managed migration transaction reached an invalid state: {}",
                    destination.display()
                ),
            },
            ManagedTransactionKind::LegacyUpdate => {
                let previous_hash = transaction
                    .previous_hash
                    .as_deref()
                    .context("Legacy managed update is missing previous hash")?;
                match (&destination_state, &managed_state) {
                    (ManagedDestinationState::Regular(hash), None) if hash == previous_hash => {
                        let metadata = fs::symlink_metadata(destination).with_context(|| {
                            format!("Failed to inspect legacy helper {}", destination.display())
                        })?;
                        verify_legacy_helper_file(destination, &metadata)?;
                        replace_regular_file(
                            destination,
                            source_contents,
                            destination_permissions.clone(),
                        )?;
                        sync_parent_directory(destination)?;
                        continue;
                    }
                    (ManagedDestinationState::Regular(hash), None) if hash == source_hash => {
                        publish_regular_file_exclusive(
                            state_path,
                            source_hash,
                            state_permissions.clone(),
                        )?;
                        continue;
                    }
                    (ManagedDestinationState::Regular(hash), Some(state))
                        if hash == source_hash && state == previous_hash =>
                    {
                        replace_regular_file(state_path, source_hash, state_permissions.clone())?;
                        sync_parent_directory(state_path)?;
                        continue;
                    }
                    (ManagedDestinationState::Regular(hash), Some(state))
                        if hash == source_hash && state == source_hash => {}
                    _ => anyhow::bail!(
                        "Legacy managed update transaction reached an invalid state: {}",
                        destination.display()
                    ),
                }
            }
            ManagedTransactionKind::Update => {
                let previous_hash = transaction
                    .previous_hash
                    .as_deref()
                    .context("Managed update transaction is missing previous hash")?;
                match (&destination_state, &managed_state) {
                    (ManagedDestinationState::Regular(hash), Some(state))
                        if hash == previous_hash && state == previous_hash =>
                    {
                        replace_regular_file(
                            destination,
                            source_contents,
                            destination_permissions.clone(),
                        )?;
                        sync_parent_directory(destination)?;
                        continue;
                    }
                    (ManagedDestinationState::Regular(hash), Some(state))
                        if hash == source_hash && state == previous_hash =>
                    {
                        replace_regular_file(state_path, source_hash, state_permissions.clone())?;
                        sync_parent_directory(state_path)?;
                        continue;
                    }
                    (ManagedDestinationState::Regular(hash), Some(state))
                        if hash == source_hash && state == source_hash => {}
                    _ => anyhow::bail!(
                        "Managed update transaction reached an invalid state: {}",
                        destination.display()
                    ),
                }
            }
        }

        repair_managed_permissions(
            destination,
            destination_permissions,
            ManagedInstallMode::OwnerExecutable,
        )?;
        finish_managed_transaction(transaction_path, transaction)?;
        println!(
            "- Resumed and completed managed file transaction: {}.",
            destination.display()
        );
        return Ok(());
    }
    anyhow::bail!(
        "Managed transaction did not converge: {}",
        transaction_path.display()
    )
}

#[cfg(test)]
fn ensure_managed_hook(
    source: &Path,
    destination: &Path,
    install_mode: ManagedInstallMode,
) -> Result<()> {
    ensure_managed_hook_with_legacy_hash(source, destination, install_mode, None)
}

fn ensure_managed_hook_with_legacy_hash(
    source: &Path,
    destination: &Path,
    install_mode: ManagedInstallMode,
    legacy_hash: Option<&str>,
) -> Result<()> {
    if let Some(parent) = destination.parent() {
        reject_symlink_directory_components(parent)?;
        #[cfg(unix)]
        let _ = open_anchored_parent(destination, true)?;
        #[cfg(not(unix))]
        if !parent.exists() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create managed hook directory {}",
                    parent.display()
                )
            })?;
        }
    }
    let source_contents = fs::read(source)
        .with_context(|| format!("Failed to read managed hook source {}", source.display()))?;
    let source_permissions = fs::metadata(source)
        .with_context(|| format!("Failed to inspect managed hook source {}", source.display()))?
        .permissions();
    let destination_permissions = installed_permissions(&source_permissions, install_mode);
    let source_hash = sha256(&source_contents);
    let state_path = managed_hook_state_path(destination);
    let state_permissions = private_file_permissions(&source_permissions);
    let transaction_path = managed_transaction_path(destination);
    let pending_transaction = read_managed_transaction(&transaction_path)?;
    if install_mode == ManagedInstallMode::PreserveSource && pending_transaction.is_some() {
        anyhow::bail!(
            "Managed transaction is not allowed for preserve-source file: {}",
            transaction_path.display()
        );
    }
    if let Some(transaction) = pending_transaction.as_ref() {
        if transaction.kind == ManagedTransactionKind::LegacyUpdate {
            let expected_legacy_hash = legacy_hash.context(
                "Legacy managed transaction is not allowed for an unrecognized destination",
            )?;
            if transaction.previous_hash.as_deref() != Some(expected_legacy_hash) {
                anyhow::bail!(
                    "Legacy managed transaction does not match the known Python helper: {}",
                    transaction_path.display()
                );
            }
        }
        resume_owner_executable_transaction(
            source,
            &source_contents,
            &source_hash,
            destination,
            &destination_permissions,
            &state_path,
            &state_permissions,
            &transaction_path,
            transaction,
        )?;
        return Ok(());
    }
    let state_exists = regular_file_exists(&state_path)?;
    let metadata = match fs::symlink_metadata(destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect {}", destination.display()));
        }
    };

    if metadata.is_none() {
        if state_exists {
            anyhow::bail!(
                "Managed hook state exists without hook {}; refusing to overwrite",
                destination.display()
            );
        }
        if install_mode == ManagedInstallMode::OwnerExecutable {
            let transaction = ManagedTransaction {
                kind: ManagedTransactionKind::Install,
                previous_hash: None,
                target_hash: source_hash.clone(),
            };
            begin_managed_transaction(&transaction_path, &transaction, &source_permissions)?;
            return resume_owner_executable_transaction(
                source,
                &source_contents,
                &source_hash,
                destination,
                &destination_permissions,
                &state_path,
                &state_permissions,
                &transaction_path,
                &transaction,
            );
        }
        copy_file_exclusive_with_permissions(source, destination, destination_permissions.clone())?;
        if let Err(error) = write_file_exclusive(&state_path, &source_hash, source_permissions) {
            let _ = remove_managed_file(destination);
            return Err(error);
        }
        println!("- Installed local managed hook: {}", destination.display());
        return Ok(());
    }

    if metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        verify_managed_symlink(source, destination)?;
        if state_exists {
            anyhow::bail!(
                "Managed hook state already exists for symlink {}; refusing to migrate",
                destination.display()
            );
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("System clock is before UNIX_EPOCH")?
            .as_nanos();
        let backup_path = destination.with_file_name(format!(
            "{}.bak.automation-link.{timestamp}",
            destination
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("block-git-write")
        ));
        copy_symlink_exclusive(destination, &backup_path)?;
        sync_parent_directory(&backup_path)?;
        if install_mode == ManagedInstallMode::OwnerExecutable {
            let transaction = ManagedTransaction {
                kind: ManagedTransactionKind::Migrate,
                previous_hash: None,
                target_hash: source_hash.clone(),
            };
            begin_managed_transaction(&transaction_path, &transaction, &source_permissions)?;
            return resume_owner_executable_transaction(
                source,
                &source_contents,
                &source_hash,
                destination,
                &destination_permissions,
                &state_path,
                &state_permissions,
                &transaction_path,
                &transaction,
            );
        }
        replace_regular_file(
            destination,
            &source_contents,
            destination_permissions.clone(),
        )?;
        write_file_exclusive(&state_path, &source_hash, source_permissions)?;
        println!(
            "- Migrated managed hook to local copy (symlink backup: {}).",
            backup_path.display()
        );
        return Ok(());
    }

    if install_mode == ManagedInstallMode::OwnerExecutable
        && let Some(metadata) = metadata.as_ref()
    {
        verify_current_user_regular_file(destination, metadata)?;
    }

    let existing = fs::read(destination)
        .with_context(|| format!("Failed to read managed hook {}", destination.display()))?;
    let existing_hash = sha256(&existing);
    let recorded = if install_mode == ManagedInstallMode::OwnerExecutable {
        inspect_managed_state(&state_path)?
    } else if state_exists {
        Some(
            fs::read_to_string(&state_path)
                .with_context(|| {
                    format!("Failed to read managed hook state {}", state_path.display())
                })?
                .trim()
                .to_owned(),
        )
    } else {
        None
    };
    let state_matches = recorded.as_deref().is_some_and(valid_sha256)
        && recorded.as_deref() == Some(existing_hash.as_str());

    // The Python installer did not write managed state for executable helpers.
    // Migrate only an exact, allowlisted old helper with the original owner and
    // mode.  The backup is durable before the journal is published; the
    // journal then makes replacement and state publication resumable.
    if install_mode == ManagedInstallMode::OwnerExecutable
        && recorded.is_none()
        && legacy_hash.is_some_and(|expected| expected == existing_hash)
    {
        let metadata = metadata
            .as_ref()
            .context("Legacy managed helper destination disappeared")?;
        verify_legacy_helper_file(destination, metadata)?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("System clock is before UNIX_EPOCH")?
            .as_nanos();
        let backup_path = destination.with_file_name(format!(
            "{}.bak.automation-legacy.{timestamp}",
            destination
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("managed-file")
        ));
        copy_file_exclusive(destination, &backup_path)?;
        sync_parent_directory(&backup_path)?;
        let backup_hash = sha256(
            fs::read(&backup_path)
                .with_context(|| format!("Failed to verify backup {}", backup_path.display()))?,
        );
        let current_hash = sha256(fs::read(destination).with_context(|| {
            format!("Failed to re-read legacy helper {}", destination.display())
        })?);
        if backup_hash != existing_hash || current_hash != existing_hash {
            anyhow::bail!(
                "Legacy managed helper changed while creating backup: {}",
                destination.display()
            );
        }

        let transaction = ManagedTransaction {
            kind: ManagedTransactionKind::LegacyUpdate,
            previous_hash: Some(existing_hash),
            target_hash: source_hash.clone(),
        };
        begin_managed_transaction(&transaction_path, &transaction, &source_permissions)?;
        return resume_owner_executable_transaction(
            source,
            &source_contents,
            &source_hash,
            destination,
            &destination_permissions,
            &state_path,
            &state_permissions,
            &transaction_path,
            &transaction,
        );
    }

    if install_mode == ManagedInstallMode::OwnerExecutable && !state_matches {
        anyhow::bail!(
            "Managed state does not match {}; refusing to adopt an unmanaged file",
            destination.display()
        );
    }
    if existing_hash != source_hash && !state_matches {
        anyhow::bail!(
            "Managed hook {} changed locally; refusing to overwrite",
            destination.display()
        );
    }
    if existing_hash == source_hash && recorded.as_deref() == Some(source_hash.as_str()) {
        if repair_managed_permissions(destination, &destination_permissions, install_mode)? {
            println!(
                "- Repaired local managed file permissions: {}.",
                destination.display()
            );
        } else {
            println!("- Local managed hook is up to date.");
        }
        return Ok(());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_nanos();
    let backup_path = destination.with_file_name(format!(
        "{}.bak.automation.{timestamp}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("block-git-write")
    ));
    copy_file_exclusive(destination, &backup_path)?;
    sync_parent_directory(&backup_path)?;
    if install_mode == ManagedInstallMode::OwnerExecutable {
        let transaction = ManagedTransaction {
            kind: ManagedTransactionKind::Update,
            previous_hash: Some(existing_hash),
            target_hash: source_hash.clone(),
        };
        begin_managed_transaction(&transaction_path, &transaction, &source_permissions)?;
        return resume_owner_executable_transaction(
            source,
            &source_contents,
            &source_hash,
            destination,
            &destination_permissions,
            &state_path,
            &state_permissions,
            &transaction_path,
            &transaction,
        );
    }
    replace_regular_file(destination, &source_contents, destination_permissions)?;
    replace_regular_file(&state_path, &source_hash, source_permissions)?;
    println!(
        "- Updated local managed hook (backup: {}).",
        backup_path.display()
    );
    Ok(())
}

fn ensure_config_unchanged(
    config_path: &Path,
    expected: &str,
    expected_symlink: bool,
) -> Result<()> {
    let metadata = fs::symlink_metadata(config_path)
        .with_context(|| format!("Failed to re-inspect {}", config_path.display()))?;
    if metadata.file_type().is_symlink() != expected_symlink {
        anyhow::bail!(
            "{} changed type while settings were being migrated",
            config_path.display()
        );
    }
    let current = fs::read_to_string(config_path)
        .with_context(|| format!("Failed to re-read {}", config_path.display()))?;
    if current != expected {
        anyhow::bail!(
            "{} changed while settings were being migrated; retry setup",
            config_path.display()
        );
    }
    Ok(())
}

pub(crate) fn replace_personal_config(
    path: &Path,
    original: &str,
    updated: &[u8],
    permissions: fs::Permissions,
) -> Result<()> {
    let temporary = write_file_temp(path, updated, permissions)?;
    let result = ensure_config_unchanged(path, original, false)
        .and_then(|()| rename_managed_file(&temporary, path));
    if result.is_err() {
        let _ = remove_managed_file(&temporary);
    }
    result
}

fn migrate_managed_config_from_template(
    codex_dir: &Path,
    template_path: &Path,
    home: &Path,
) -> Result<()> {
    let managed_root = canonical_or_absolute(&codex_dir.join("worktrees"))?;
    migrate_managed_config_from_template_with_root(codex_dir, template_path, &managed_root, home)
}

fn migrate_managed_config_from_template_with_root(
    codex_dir: &Path,
    template_path: &Path,
    managed_root: &Path,
    home: &Path,
) -> Result<()> {
    let config_path = codex_dir.join("config.toml");
    let metadata = match fs::symlink_metadata(&config_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect {}", config_path.display()));
        }
    };
    let is_symlink = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink());

    if metadata.is_none() {
        let template = fs::read_to_string(template_path)
            .with_context(|| format!("Failed to read {}", template_path.display()))?;
        let installed = ensure_managed_workspace_root(&template, managed_root)?;
        let permissions = fs::metadata(template_path)
            .with_context(|| {
                format!(
                    "Failed to inspect permissions for {}",
                    template_path.display()
                )
            })?
            .permissions();
        write_file_exclusive(&config_path, &installed, permissions)?;
        println!("- Installed base config: {}", config_path.display());
        return Ok(());
    }

    let existing = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read {}", config_path.display()))?;
    let template = fs::read_to_string(template_path)
        .with_context(|| format!("Failed to read {}", template_path.display()))?;
    let migrated = merge_managed_config_with_root(&template, &existing, managed_root, home)?;
    if migrated == existing && !is_symlink {
        println!("- Shared Codex settings are up to date.");
        return Ok(());
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_nanos();
    let backup_path = codex_dir.join(format!("config.toml.bak.automation.{timestamp}"));
    copy_file_exclusive(&config_path, &backup_path)?;
    let permissions = fs::metadata(&config_path)
        .with_context(|| {
            format!(
                "Failed to inspect permissions for {}",
                config_path.display()
            )
        })?
        .permissions();
    let temp_path = write_file_temp(&config_path, &migrated, permissions)?;
    if let Err(error) = ensure_config_unchanged(&config_path, &existing, is_symlink) {
        let _ = remove_managed_file(&temp_path);
        return Err(error);
    }
    if is_symlink {
        let symlink_backup_path =
            codex_dir.join(format!("config.toml.bak.automation-link.{timestamp}"));
        if let Err(error) = copy_symlink_exclusive(&config_path, &symlink_backup_path) {
            let _ = remove_managed_file(&temp_path);
            return Err(error);
        }
        if let Err(write_error) = rename_managed_file(&temp_path, &config_path) {
            let _ = remove_managed_file(&temp_path);
            return Err(write_error).context(format!(
                "Failed to atomically replace symlink {}; the original remains in place",
                config_path.display()
            ));
        }
        println!(
            "- Updated shared Codex settings (contents backup: {}, symlink backup: {}).",
            backup_path.display(),
            symlink_backup_path.display()
        );
        return Ok(());
    }
    if let Err(error) = rename_managed_file(&temp_path, &config_path) {
        let _ = remove_managed_file(&temp_path);
        return Err(error).with_context(|| format!("Failed to update {}", config_path.display()));
    }
    println!(
        "- Updated shared Codex settings (backup: {}).",
        backup_path.display()
    );
    Ok(())
}

fn migrate_managed_config(codex_dir: &Path, home: &Path) -> Result<()> {
    let dotfiles_path = std::env::current_dir().context("Failed to get current directory")?;
    let template_path = dotfiles_path.join(CODEX_CONFIG_TEMPLATE);
    migrate_managed_config_from_template(codex_dir, &template_path, home)
}

fn archive_retired_profiles(codex_dir: &Path) -> Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_secs();
    for name in ["teacher.config.toml", "autonomous.config.toml"] {
        let profile_path = codex_dir.join(name);
        if !profile_path.exists() {
            continue;
        }
        let backup_path = codex_dir.join(format!("{name}.bak.retired.{timestamp}"));
        match fs::symlink_metadata(&backup_path) {
            Ok(_) => anyhow::bail!(
                "Retired profile backup already exists: {}",
                backup_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to inspect retired profile backup {}",
                        backup_path.display()
                    )
                });
            }
        }
        rename_managed_file(&profile_path, &backup_path).with_context(|| {
            format!(
                "Failed to archive retired profile {} to {}",
                profile_path.display(),
                backup_path.display()
            )
        })?;
        println!(
            "- Archived retired profile {} to {}.",
            profile_path.display(),
            backup_path.display()
        );
    }
    Ok(())
}

// 初期のPython installerは、hookをdotfiles内のsourceへのsymlinkとして配置した。
// Rust移行でそのsourceは削除されたため、参照先が消えた完全一致のsymlinkだけを
// 旧配置と認める。別の参照先、参照先が残るもの、hash stateを伴うものは拒否する。
fn is_retired_legacy_hook_symlink(
    path: &Path,
    metadata: &fs::Metadata,
    retired_source: &Path,
) -> Result<bool> {
    if !metadata.file_type().is_symlink() {
        return Ok(false);
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() {
        anyhow::bail!(
            "Legacy hook symlink must be owned by the current user: {}",
            path.display()
        );
    }
    let target = fs::read_link(path)
        .with_context(|| format!("Failed to read legacy hook symlink {}", path.display()))?;
    if target != retired_source {
        anyhow::bail!(
            "Legacy hook symlink points to an unexpected target: {} -> {} (expected {}; run setup from the dotfiles checkout it was installed from)",
            path.display(),
            target.display(),
            retired_source.display()
        );
    }
    match fs::symlink_metadata(retired_source) {
        Ok(_) => anyhow::bail!(
            "Legacy hook symlink target still exists: {}",
            retired_source.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect legacy hook symlink target {}",
                    retired_source.display()
                )
            });
        }
    }
    let state = managed_hook_state_path(path);
    match fs::symlink_metadata(&state) {
        Ok(_) => anyhow::bail!(
            "Legacy hook symlink must not have managed state: {}",
            state.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error)
            .with_context(|| format!("Failed to inspect legacy hook state {}", state.display())),
    }
}

fn legacy_hook_backup_path(path: &Path, timestamp: u128) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Legacy hook file name is not UTF-8")?;
    let backup = path.with_file_name(format!("{file_name}.bak.rust-migration.{timestamp}"));
    match fs::symlink_metadata(&backup) {
        Ok(_) => anyhow::bail!("Legacy hook backup already exists: {}", backup.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(backup),
        Err(error) => Err(error)
            .with_context(|| format!("Failed to inspect legacy hook backup {}", backup.display())),
    }
}

fn migration_timestamp() -> Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before UNIX_EPOCH")?
        .as_nanos())
}

fn archive_legacy_python_hook(
    path: &Path,
    expected_hash: &str,
    retired_source: &Path,
) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect legacy hook {}", path.display()));
        }
    };
    if is_retired_legacy_hook_symlink(path, &metadata, retired_source)? {
        let backup = legacy_hook_backup_path(path, migration_timestamp()?)?;
        rename_managed_file(path, &backup).with_context(|| {
            format!(
                "Failed to archive legacy hook symlink {} to {}",
                path.display(),
                backup.display()
            )
        })?;
        sync_parent_directory(&backup)?;
        println!(
            "- Archived retired Python hook symlink {} to {}.",
            path.display(),
            backup.display()
        );
        return Ok(true);
    }
    verify_current_user_regular_file(path, &metadata)?;
    let contents =
        fs::read(path).with_context(|| format!("Failed to read legacy hook {}", path.display()))?;
    if sha256(&contents) != expected_hash {
        println!(
            "- Left non-managed legacy hook path unchanged: {}.",
            path.display()
        );
        return Ok(false);
    }

    let state = managed_hook_state_path(path);
    let archive_state = match fs::symlink_metadata(&state) {
        Ok(state_metadata) => {
            verify_current_user_regular_file(&state, &state_metadata)?;
            let recorded = fs::read_to_string(&state)
                .with_context(|| format!("Failed to read legacy hook state {}", state.display()))?;
            recorded.trim() == expected_hash
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to inspect legacy hook state {}", state.display())
            });
        }
    };

    let timestamp = migration_timestamp()?;
    let backup = legacy_hook_backup_path(path, timestamp)?;
    rename_managed_file(path, &backup).with_context(|| {
        format!(
            "Failed to archive legacy hook {} to {}",
            path.display(),
            backup.display()
        )
    })?;
    sync_parent_directory(&backup)?;

    if archive_state {
        let state_name = state
            .file_name()
            .and_then(|name| name.to_str())
            .context("Legacy hook state file name is not UTF-8")?;
        let state_backup =
            state.with_file_name(format!("{state_name}.bak.rust-migration.{timestamp}"));
        rename_managed_file(&state, &state_backup).with_context(|| {
            format!(
                "Failed to archive legacy hook state {} to {}",
                state.display(),
                state_backup.display()
            )
        })?;
        sync_parent_directory(&state_backup)?;
    }
    println!(
        "- Archived retired Python hook {} to {}.",
        path.display(),
        backup.display()
    );
    Ok(true)
}

fn retired_legacy_hook_source(dotfiles_path: &Path, name: &str) -> PathBuf {
    dotfiles_path.join(".codex/hooks").join(name)
}

fn archive_legacy_python_hooks(codex_dir: &Path, dotfiles_path: &Path) -> Result<()> {
    let hooks = codex_dir.join("hooks");
    for (name, expected_hash) in LEGACY_PYTHON_HOOKS {
        archive_legacy_python_hook(
            &hooks.join(name),
            expected_hash,
            &retired_legacy_hook_source(dotfiles_path, name),
        )?;
    }
    Ok(())
}

fn validate_absolute_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        anyhow::bail!("CODEX_HOME must be an absolute path: {}", path.display());
    }
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        anyhow::bail!(
            "CODEX_HOME must not contain parent traversal: {}",
            path.display()
        );
    }

    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                anyhow::bail!(
                    "symlink path component is not allowed: {}",
                    current.display()
                );
            }
            Ok(metadata) if !metadata.file_type().is_dir() && current != path => {
                anyhow::bail!("path component is not a directory: {}", current.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to inspect path {}", current.display()));
            }
        }
    }
    Ok(())
}

pub(crate) fn resolve_codex_home(home: &Path) -> Result<PathBuf> {
    let configured = std::env::var_os("CODEX_HOME");
    let candidate = configured
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    validate_absolute_path(&candidate)?;
    if let Ok(metadata) = fs::symlink_metadata(&candidate) {
        if metadata.file_type().is_symlink() {
            anyhow::bail!("CODEX_HOME must not be a symlink: {}", candidate.display());
        }
        if !metadata.file_type().is_dir() {
            anyhow::bail!("CODEX_HOME must be a directory: {}", candidate.display());
        }
    }
    Ok(candidate)
}

fn validate_setup_home(configured: PathBuf, account: PathBuf) -> Result<PathBuf> {
    validate_absolute_path(&configured)?;
    validate_absolute_path(&account)?;
    if configured != account {
        anyhow::bail!(
            "HOME must match the current account home: configured={}, account={}",
            configured.display(),
            account.display()
        );
    }
    Ok(account)
}

#[cfg(unix)]
pub(crate) fn account_home_dir() -> Result<PathBuf> {
    const DEFAULT_BUFFER: usize = 16 * 1024;
    const MAX_BUFFER: usize = 1024 * 1024;
    // SAFETY: getuid and sysconf do not dereference pointers or retain state supplied by Rust.
    let uid = unsafe { libc::getuid() };
    let suggested = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut size = if suggested > 0 {
        usize::try_from(suggested).unwrap_or(DEFAULT_BUFFER)
    } else {
        DEFAULT_BUFFER
    }
    .clamp(DEFAULT_BUFFER, MAX_BUFFER);
    loop {
        let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0_u8; size];
        // SAFETY: record, buffer, and result are valid writable storage for the duration of
        // getpwuid_r. The returned pw_dir points into buffer and is copied before it is dropped.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                record.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && size < MAX_BUFFER {
            size = (size * 2).min(MAX_BUFFER);
            continue;
        }
        if status != 0 {
            return Err(std::io::Error::from_raw_os_error(status))
                .context("Failed to resolve current account home");
        }
        if result.is_null() {
            anyhow::bail!("Current account is missing from the password database");
        }
        // SAFETY: a successful getpwuid_r initialized record and returned a non-null result.
        let record = unsafe { record.assume_init() };
        if record.pw_dir.is_null() {
            anyhow::bail!("Current account home is missing from the password database");
        }
        // SAFETY: POSIX passwd strings are NUL-terminated and remain valid while buffer lives.
        let bytes = unsafe { CStr::from_ptr(record.pw_dir) }.to_bytes();
        if bytes.is_empty() {
            anyhow::bail!("Current account home is empty");
        }
        return Ok(PathBuf::from(OsStr::from_bytes(bytes)));
    }
}

#[cfg(unix)]
pub(crate) fn setup_home_dir() -> Result<PathBuf> {
    let configured = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("HOME must be set to the current account home")?;
    validate_setup_home(configured, account_home_dir()?)
}

#[cfg(not(unix))]
pub(crate) fn setup_home_dir() -> Result<PathBuf> {
    let home = home::home_dir().context("Cannot find home directory")?;
    validate_absolute_path(&home)?;
    Ok(home)
}

fn ensure_private_directory(path: &Path) -> Result<()> {
    validate_absolute_path(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "Managed directory must not be a symlink: {}",
                path.display()
            );
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            anyhow::bail!("Managed path must be a directory: {}", path.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                let anchor = path.join(".managed-directory-anchor");
                let _ = open_anchored_parent(&anchor, true)?;
            }
            #[cfg(not(unix))]
            fs::create_dir_all(path)
                .with_context(|| format!("Failed to create directory {}", path.display()))?;
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect directory {}", path.display()));
        }
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect directory {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        anyhow::bail!(
            "Managed path must be a regular directory: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        let directory = open_directory(path, "managed private directory")?;
        // SAFETY: directory remains open for this call.
        if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("Failed to set private permissions on {}", path.display())
            });
        }
    }
    Ok(())
}

fn preflight_private_directory(path: &Path) -> Result<()> {
    validate_absolute_path(path)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect directory {}", path.display()));
        }
    };
    if !trusted_directory_metadata(&metadata) {
        anyhow::bail!(
            "Existing managed directory is not private: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() || metadata.mode() & 0o022 != 0 {
        anyhow::bail!(
            "Existing managed directory has unsafe owner or mode: {}",
            path.display()
        );
    }
    Ok(())
}

fn preflight_config_state(codex_dir: &Path, template_path: &Path, home: &Path) -> Result<()> {
    let template_metadata = fs::symlink_metadata(template_path).with_context(|| {
        format!(
            "Failed to inspect config template {}",
            template_path.display()
        )
    })?;
    verify_current_user_regular_file(template_path, &template_metadata)?;
    let template = fs::read_to_string(template_path)
        .with_context(|| format!("Failed to read config template {}", template_path.display()))?;
    let managed_root = canonical_or_absolute(&codex_dir.join("worktrees"))?;
    let config_path = codex_dir.join("config.toml");
    let metadata = match fs::symlink_metadata(&config_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect config {}", config_path.display()));
        }
    };
    if let Some(metadata) = metadata {
        if metadata.file_type().is_symlink() {
            let target = fs::canonicalize(&config_path).with_context(|| {
                format!("Failed to resolve config symlink {}", config_path.display())
            })?;
            let target_metadata = fs::symlink_metadata(&target)
                .with_context(|| format!("Failed to inspect config target {}", target.display()))?;
            verify_current_user_regular_file(&target, &target_metadata)?;
        } else {
            verify_current_user_regular_file(&config_path, &metadata)?;
        }
        let existing = fs::read_to_string(&config_path)
            .with_context(|| format!("Failed to read config {}", config_path.display()))?;
        merge_managed_config_with_root(&template, &existing, &managed_root, home)?;
    } else {
        ensure_managed_workspace_root(&template, &managed_root)?;
    }
    Ok(())
}

fn preflight_retired_state(codex_dir: &Path, dotfiles_path: &Path) -> Result<()> {
    preflight_private_directory(&codex_dir.join("hooks"))?;
    for name in ["teacher.config.toml", "autonomous.config.toml"] {
        let path = codex_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => verify_current_user_regular_file(&path, &metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to inspect retired profile {}", path.display())
                });
            }
        }
    }
    let hooks = codex_dir.join("hooks");
    for (name, expected_hash) in LEGACY_PYTHON_HOOKS {
        let path = hooks.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to inspect legacy hook {}", path.display()));
            }
        };
        if is_retired_legacy_hook_symlink(
            &path,
            &metadata,
            &retired_legacy_hook_source(dotfiles_path, name),
        )? {
            continue;
        }
        verify_current_user_regular_file(&path, &metadata)?;
        let contents = fs::read(&path)
            .with_context(|| format!("Failed to read legacy hook {}", path.display()))?;
        if sha256(&contents) != *expected_hash {
            continue;
        }
        let state = managed_hook_state_path(&path);
        match fs::symlink_metadata(&state) {
            Ok(state_metadata) => {
                verify_current_user_regular_file(&state, &state_metadata)?;
                #[cfg(unix)]
                if state_metadata.mode() & 0o077 != 0 {
                    anyhow::bail!("Legacy hook state is not private: {}", state.display());
                }
                let recorded = fs::read_to_string(&state).with_context(|| {
                    format!("Failed to read legacy hook state {}", state.display())
                })?;
                if recorded.trim() != *expected_hash {
                    anyhow::bail!("Legacy hook state does not match: {}", state.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to inspect legacy hook state {}", state.display())
                });
            }
        }
    }
    Ok(())
}

fn preflight_operation_transaction(codex_dir: &Path) -> Result<Option<String>> {
    let path = codex_dir.join(SETUP_TRANSACTION_NAME);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to inspect setup transaction {}", path.display())
            });
        }
    };
    verify_current_user_regular_file(&path, &metadata)?;
    #[cfg(unix)]
    if metadata.mode() & 0o077 != 0 {
        anyhow::bail!("Setup transaction is not private: {}", path.display());
    }
    let contents = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read setup transaction {}", path.display()))?;
    if ![SETUP_TRANSACTION_CONTENTS, REFRESH_TRANSACTION_CONTENTS].contains(&contents.as_str()) {
        anyhow::bail!("Setup transaction is invalid: {}", path.display());
    }
    Ok(Some(contents))
}

#[cfg(unix)]
struct GuardrailOperationLock {
    _file: OwnedFd,
}

#[cfg(unix)]
impl GuardrailOperationLock {
    fn acquire(home: &Path) -> Result<Self> {
        let path = home.join(GUARDRAIL_OPERATION_LOCK_NAME);
        let (parent, name) = open_anchored_parent(&path, false)?;
        // SAFETY: parent and name remain valid; the returned descriptor is owned here.
        let descriptor = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if descriptor < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Failed to open guardrail lock {}", path.display()));
        }
        // SAFETY: openat returned a new descriptor owned by this guard.
        let file = unsafe { OwnedFd::from_raw_fd(descriptor) };
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: file is open and stat points to writable storage.
        if unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Failed to inspect guardrail lock {}", path.display()));
        }
        // SAFETY: fstat succeeded and initialized stat.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || stat.st_uid != current_uid()
            || stat.st_mode & 0o077 != 0
            || stat.st_nlink != 1
        {
            anyhow::bail!(
                "Guardrail lock has an unsafe owner, mode, link count, or file type: {}",
                path.display()
            );
        }
        // SAFETY: file is an open regular-file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                anyhow::bail!("Another Codex guardrail operation is active");
            }
            return Err(error)
                .with_context(|| format!("Failed to lock guardrail operation {}", path.display()));
        }
        sync_open_directory(&parent, &path)?;
        Ok(Self { _file: file })
    }
}

#[cfg(not(unix))]
struct GuardrailOperationLock;

#[cfg(not(unix))]
impl GuardrailOperationLock {
    fn acquire(_home: &Path) -> Result<Self> {
        anyhow::bail!("Codex guardrail operation locking is supported only on Unix")
    }
}

fn preflight_expected_operation(codex_dir: &Path, expected: &str) -> Result<bool> {
    match preflight_operation_transaction(codex_dir)? {
        None => Ok(false),
        Some(contents) if contents == expected => Ok(true),
        Some(_) => anyhow::bail!("Another Codex guardrail operation is incomplete"),
    }
}

fn begin_operation_transaction(codex_dir: &Path, contents: &str, label: &str) -> Result<()> {
    if preflight_expected_operation(codex_dir, contents)? {
        println!("- Resuming the interrupted {label} transaction.");
        return Ok(());
    }
    let path = codex_dir.join(SETUP_TRANSACTION_NAME);
    publish_regular_file_exclusive(
        &path,
        contents,
        private_file_permissions(&fs::metadata(codex_dir)?.permissions()),
    )
}

fn complete_operation_transaction(codex_dir: &Path, contents: &str, label: &str) -> Result<()> {
    let path = codex_dir.join(SETUP_TRANSACTION_NAME);
    if !preflight_expected_operation(codex_dir, contents)? {
        anyhow::bail!("{label} transaction disappeared before completion");
    }
    remove_managed_file(&path)
        .with_context(|| format!("Failed to complete {label} transaction {}", path.display()))?;
    sync_parent_directory(&path)
}

fn preflight_setup_transaction(codex_dir: &Path) -> Result<bool> {
    preflight_expected_operation(codex_dir, SETUP_TRANSACTION_CONTENTS)
}

fn begin_setup_transaction(codex_dir: &Path) -> Result<()> {
    begin_operation_transaction(
        codex_dir,
        SETUP_TRANSACTION_CONTENTS,
        "Rust guardrail setup",
    )
}

fn complete_setup_transaction(codex_dir: &Path) -> Result<()> {
    complete_operation_transaction(codex_dir, SETUP_TRANSACTION_CONTENTS, "setup")
}

fn preflight_refresh_transaction(codex_dir: &Path) -> Result<bool> {
    preflight_expected_operation(codex_dir, REFRESH_TRANSACTION_CONTENTS)
}

fn begin_refresh_transaction(codex_dir: &Path) -> Result<()> {
    begin_operation_transaction(
        codex_dir,
        REFRESH_TRANSACTION_CONTENTS,
        "Codex guardrail refresh",
    )
}

fn complete_refresh_transaction(codex_dir: &Path) -> Result<()> {
    complete_operation_transaction(codex_dir, REFRESH_TRANSACTION_CONTENTS, "refresh")
}

fn canonical_or_absolute(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        fs::canonicalize(path)
            .with_context(|| format!("Failed to resolve managed path {}", path.display()))
    } else {
        Ok(path.to_path_buf())
    }
}

fn normalize_absolute_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn reject_cargo_configuration(dotfiles_path: &Path, home: &Path) -> Result<()> {
    let mut directories = dotfiles_path
        .ancestors()
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    if !directories.iter().any(|directory| directory == home) {
        directories.push(home.to_path_buf());
    }
    for directory in directories {
        for name in ["config", "config.toml"] {
            let path = directory.join(".cargo").join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => anyhow::bail!(
                    "Cargo configuration is not allowed during guardrail build: {}",
                    path.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("Failed to inspect Cargo configuration {}", path.display())
                    });
                }
            }
        }
    }
    Ok(())
}

fn valid_release_binary_magic(magic: [u8; 4]) -> bool {
    #[cfg(target_os = "linux")]
    {
        magic == *b"\x7fELF"
    }
    #[cfg(target_os = "macos")]
    {
        matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = magic;
        true
    }
}

fn verify_release_binary(target_dir: &Path, binary: &Path) -> Result<()> {
    let expected = target_dir
        .join("release")
        .join(format!("cli{}", std::env::consts::EXE_SUFFIX));
    if binary != expected {
        anyhow::bail!(
            "Release artifact provenance path is unexpected: {}",
            binary.display()
        );
    }
    validate_absolute_path(binary)?;
    validate_trusted_path_components(binary, false)?;
    let metadata = fs::symlink_metadata(binary)
        .with_context(|| format!("Failed to inspect release artifact {}", binary.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
        anyhow::bail!(
            "Release artifact is not a non-empty regular file: {}",
            binary.display()
        );
    }
    #[cfg(unix)]
    if !trusted_user_owner(&metadata)
        || metadata.mode() & 0o022 != 0
        || metadata.mode() & 0o111 == 0
    {
        anyhow::bail!(
            "Release artifact has unsafe owner or mode: {}",
            binary.display()
        );
    }
    let mut file = fs::File::open(binary)
        .with_context(|| format!("Failed to open release artifact {}", binary.display()))?;
    let mut magic = [0_u8; 4];
    file.read_exact(&mut magic)
        .with_context(|| format!("Failed to read release artifact {}", binary.display()))?;
    if !valid_release_binary_magic(magic) {
        anyhow::bail!(
            "Release artifact has an invalid executable format: {}",
            binary.display()
        );
    }
    Ok(())
}

fn preflight_setup_state(home: &Path, codex_dir: &Path, dotfiles_path: &Path) -> Result<()> {
    validate_absolute_path(dotfiles_path)?;
    preflight_private_directory(codex_dir)?;
    preflight_private_directory(&codex_dir.join("worktrees"))?;
    for (source, destination) in CODEX_FILES {
        preflight_shared_symlink(dotfiles_path, home, source, destination)?;
    }
    for (source, destination) in CODEX_DIRS {
        preflight_shared_symlink(dotfiles_path, home, source, destination)?;
    }
    if codex_dir != home.join(".codex") {
        for (source, destination) in ACTIVE_CODEX_LINKS {
            preflight_shared_symlink(dotfiles_path, codex_dir, source, destination)?;
        }
    }
    preflight_config_state(codex_dir, &dotfiles_path.join(CODEX_CONFIG_TEMPLATE), home)?;
    preflight_retired_state(codex_dir, dotfiles_path)?;
    preflight_setup_transaction(codex_dir)?;
    preflight_managed_binary_paths(home)?;
    validate_absolute_path(&dotfiles_path.join("target/release"))?;
    Ok(())
}

fn build_managed_binary(dotfiles_path: &Path, home: &Path, target_dir: &Path) -> Result<PathBuf> {
    println!("\nBuilding optimized Codex guardrail binary...");
    reject_cargo_configuration(dotfiles_path, home)?;
    let cargo = trusted_user_executable(home, CARGO_RELATIVE_PATH, "Cargo")?;
    let rustc = trusted_rustc_path(home)?;
    let mut command = Command::new(cargo);
    process::clear_environment(&mut command);
    command
        .current_dir(dotfiles_path)
        .env("HOME", home)
        .env("PATH", SYSTEM_BUILD_PATH)
        .env("RUSTC", rustc)
        .env("CARGO_TARGET_DIR", target_dir)
        .args(["build", "--release", "--locked", "-p", "cli"]);
    let output = process::run(&mut command, RELEASE_BUILD_TIMEOUT)
        .context("Failed to build the Codex guardrail binary")?;
    if !output.status.success() {
        anyhow::bail!(
            "Failed to build the Codex guardrail binary (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let binary = target_dir
        .join("release")
        .join(format!("cli{}", std::env::consts::EXE_SUFFIX));
    verify_release_binary(target_dir, &binary)?;
    Ok(binary)
}

/// task worktreeでdelivery安全境界を変更した場合に、共有symlinkやconfigを変更せず、
/// hashとpending transactionで管理されるguard/helper binaryだけを更新する。
pub fn refresh_guardrails() -> Result<()> {
    println!("🛡️ Refreshing managed Codex guardrail binaries...\n");
    let home = setup_home_dir()?;
    let codex_dir = resolve_codex_home(&home)?;
    let dotfiles_path = std::env::current_dir().context("Failed to get current directory")?;
    validate_absolute_path(&dotfiles_path)?;
    let target_dir = worktree::managed_refresh_target(&dotfiles_path)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let _operation_lock = GuardrailOperationLock::acquire(&home)?;
    preflight_private_directory(&codex_dir)?;
    preflight_refresh_transaction(&codex_dir)?;
    preflight_managed_binary_paths(&home)?;
    validate_absolute_path(&target_dir.join("release"))?;

    let managed_binary = build_managed_binary(&dotfiles_path, &home, &target_dir)?;
    preflight_managed_binary_destinations(&managed_binary, &home)?;
    begin_refresh_transaction(&codex_dir)?;
    for destination in MANAGED_BINARY_DESTINATIONS {
        ensure_managed_hook_with_legacy_hash(
            &managed_binary,
            &home.join(destination),
            ManagedInstallMode::OwnerExecutable,
            legacy_hash_for_destination(destination),
        )?;
    }
    complete_refresh_transaction(&codex_dir)?;
    println!("\n✅ Managed Codex guardrail binaries refreshed.");
    Ok(())
}

pub fn setup() -> Result<()> {
    println!("🧠 Setting up Codex CLI...\n");
    let home = setup_home_dir()?;
    let helper_directory = home.join(".local/bin");
    let helper_on_path = std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|path| path == helper_directory));
    if !helper_on_path {
        anyhow::bail!(
            "{} must be present in PATH before installing Codex helpers",
            helper_directory.display()
        );
    }
    preflight_task_path(&home, &std::env::var_os("PATH").unwrap_or_default())?;
    let codex_dir = resolve_codex_home(&home)?;
    let dotfiles_path = std::env::current_dir().context("Failed to get current directory")?;
    let _operation_lock = GuardrailOperationLock::acquire(&home)?;
    preflight_setup_state(&home, &codex_dir, &dotfiles_path)?;

    let codex_binary = codex_binary_path(&home).with_context(|| {
        format!(
            "Codex CLI must already be installed at {} (automatic npm install is disabled)",
            home.join(CODEX_RELATIVE_PATH).display()
        )
    })?;
    println!(
        "Codex CLI is already installed at {}.",
        codex_binary.display()
    );
    codex_check(&codex_binary)?;

    let managed_binary =
        build_managed_binary(&dotfiles_path, &home, &dotfiles_path.join("target"))?;
    preflight_managed_binary_destinations(&managed_binary, &home)?;

    if !codex_dir.exists() {
        println!("\nCreating CODEX_HOME directory: {}", codex_dir.display());
    }
    ensure_private_directory(&codex_dir)?;
    let managed_worktree_root = codex_dir.join("worktrees");
    ensure_private_directory(&managed_worktree_root)?;
    begin_setup_transaction(&codex_dir)?;

    println!("\nLinking shared configuration files...");
    for (source, dest) in CODEX_FILES {
        ensure_shared_symlink(&dotfiles_path, &home, source, dest)?;
    }
    for destination in MANAGED_BINARY_DESTINATIONS {
        ensure_managed_hook_with_legacy_hash(
            &managed_binary,
            &home.join(destination),
            ManagedInstallMode::OwnerExecutable,
            legacy_hash_for_destination(destination),
        )?;
    }
    println!("\nLinking shared skill and agent directories...");
    for (source, dest) in CODEX_DIRS {
        ensure_shared_symlink(&dotfiles_path, &home, source, dest)?;
    }
    if codex_dir != home.join(".codex") {
        for (source, destination) in ACTIVE_CODEX_LINKS {
            ensure_shared_symlink(&dotfiles_path, &codex_dir, source, destination)?;
        }
    }

    backup_legacy_config(&codex_dir)?;
    archive_retired_profiles(&codex_dir)?;

    println!("\nMigrating shared Codex settings...");
    migrate_managed_config(&codex_dir, &home)?;
    archive_legacy_python_hooks(&codex_dir, &dotfiles_path)?;
    let mut task_check = Command::new(home.join(".local/bin/codex-task"));
    process::clear_environment(&mut task_check);
    task_check
        .env("HOME", &home)
        .env("PATH", SYSTEM_BUILD_PATH)
        .arg("--version");
    let task_check = process::run(&mut task_check, TOOL_CHECK_TIMEOUT)
        .context("導入済みcodex-taskを実行できません")?;
    if !task_check.status.success()
        || !String::from_utf8_lossy(&task_check.stdout).starts_with("codex-task ")
    {
        anyhow::bail!("導入済みcodex-taskのversionを確認できません");
    }
    complete_setup_transaction(&codex_dir)?;
    // Claude Code・Antigravity・人間の操作と共通のGit global hook。
    crate::git_hooks::install(&dotfiles_path, &home)?;

    println!("\n✅ Codex CLI setup completed!");
    println!("\n💡 Next steps:");
    println!("   1. Run 'codex login' if authentication is not configured");
    println!("   2. Run 'codex' (codex-autonomous + auto-review is the default)");
    println!("   3. Restart Codex after installation so permissions are reloaded");

    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::account_home_dir;
    #[cfg(unix)]
    use super::ensure_shared_symlink;
    use super::{
        CODEX_DIRS, LEGACY_CODEX_DELIVERY_SHA256, LEGACY_CODEX_WORKTREE_SHA256,
        MANAGED_BINARY_DESTINATIONS, MANAGED_HOOK_COMMAND, MANAGED_HOOK_DESTINATION,
        MANAGED_PERMISSION_PROFILE, MANAGED_STOP_HOOK_COMMAND, ManagedInstallMode,
        ManagedTransaction, ManagedTransactionKind, PYTHON_MANAGED_HOOK_COMMAND,
        RETIRED_HOOK_COMMAND, archive_legacy_python_hook, begin_managed_transaction,
        begin_refresh_transaction, begin_setup_transaction, complete_refresh_transaction,
        complete_setup_transaction, contains_legacy_profile_config, copy_file_exclusive,
        ensure_config_unchanged, ensure_managed_hook, ensure_managed_hook_with_legacy_hash,
        ensure_managed_workspace_root, ensure_private_directory, legacy_hash_for_destination,
        managed_hook_state_path, managed_transaction_path, merge_managed_config,
        merge_managed_config_with_root, migrate_managed_config_from_template,
        migrate_managed_config_from_template_with_root, preflight_config_state,
        preflight_managed_binary_destination, preflight_operation_transaction,
        preflight_refresh_transaction, preflight_setup_transaction, preflight_shared_symlink,
        publish_regular_file_exclusive, reject_cargo_configuration, sha256,
        trusted_user_executable, valid_release_binary_magic, validate_managed_feature_value_types,
        validate_setup_home, verify_managed_symlink, write_file_exclusive,
    };
    #[cfg(unix)]
    use super::{archive_legacy_python_hooks, preflight_retired_state};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDirectory(PathBuf);

    fn write_pending_transaction(
        source: &Path,
        destination: &Path,
        kind: ManagedTransactionKind,
        previous_hash: Option<String>,
        target_hash: String,
    ) {
        let permissions = fs::metadata(source)
            .expect("inspect transaction source")
            .permissions();
        begin_managed_transaction(
            &managed_transaction_path(destination),
            &ManagedTransaction {
                kind,
                previous_hash,
                target_hash,
            },
            &permissions,
        )
        .expect("write pending transaction");
    }

    #[test]
    fn managed_binary_destinations_include_hook_and_helpers() {
        assert_eq!(
            MANAGED_BINARY_DESTINATIONS,
            &[
                ".codex/hooks/block-git-write",
                ".local/bin/codex-worktree",
                ".local/bin/codex-delivery",
                ".local/bin/codex-discussions",
                ".local/bin/codex-task",
                ".local/bin/codex-trash",
                ".local/bin/codex-gasostudy-control-plane",
                ".local/bin/runner-storage-cleanup",
            ]
        );
    }

    #[test]
    fn setup_rejects_a_shadowing_task_binary_before_installing() {
        let directory = TestDirectory::new("task-path");
        let early = directory.path().join("early");
        fs::create_dir(&early).unwrap();
        let home = directory.path().join("home");
        fs::create_dir(&home).unwrap();
        let paths = std::env::join_paths([early.clone(), home.join(".local/bin")]).unwrap();
        assert!(super::preflight_task_path(&home, &paths).is_ok());
        fs::write(early.join("codex-trash"), "unknown binary").unwrap();
        assert!(super::preflight_task_path(&home, &paths).is_err());
        fs::remove_file(early.join("codex-trash")).unwrap();
        fs::write(early.join("codex-task"), "unknown binary").unwrap();
        assert!(super::preflight_task_path(&home, &paths).is_err());
    }

    #[test]
    fn shared_directories_include_skills_and_custom_agents() {
        assert_eq!(
            CODEX_DIRS,
            &[
                (".agents/skills", ".agents/skills"),
                (".codex/agents", ".codex/agents"),
            ]
        );
    }

    #[test]
    fn custom_agents_are_non_writing_luna_xhigh_profiles() {
        for contents in [
            include_str!("../../../.codex/agents/explorer.toml"),
            include_str!("../../../.codex/agents/reviewer.toml"),
        ] {
            let document = contents
                .parse::<toml_edit::DocumentMut>()
                .expect("parse custom agent profile");
            assert!(
                document["name"]
                    .as_str()
                    .is_some_and(|name| !name.is_empty())
            );
            assert_eq!(document["model"].as_str(), Some("gpt-6-luna"));
            assert_eq!(document["model_reasoning_effort"].as_str(), Some("xhigh"));
            assert!(
                document["developer_instructions"]
                    .as_str()
                    .is_some_and(|instructions| instructions.contains("状態を変更しない"))
            );
            assert!(document.get("sandbox_mode").is_none());
        }
    }

    #[test]
    fn base_config_uses_a_git_writable_permission_profile() {
        let document = include_str!("../../../.codex/config.base.toml")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse base config");

        assert_eq!(document["model"].as_str(), Some("gpt-6.1-sol"));
        assert_eq!(document["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(
            document["agents"]["default_subagent_model"].as_str(),
            Some("gpt-6-luna")
        );
        assert_eq!(
            document["agents"]["default_subagent_reasoning_effort"].as_str(),
            Some("xhigh")
        );
        assert_eq!(
            document["default_permissions"].as_str(),
            Some(MANAGED_PERMISSION_PROFILE)
        );
        assert!(document.get("sandbox_mode").is_none());
        assert!(document.get("sandbox_workspace_write").is_none());
        assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(document["features"]["goals"].as_bool(), Some(true));
        assert_eq!(
            document["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(false)
        );
        for key in [
            "limit_tokens",
            "reminder_interval_tokens",
            "reminder_at_remaining_tokens",
            "prefill_token_weight",
            "sampling_token_weight",
        ] {
            assert!(
                document["features"]["rollout_budget"].get(key).is_none(),
                "rollout budget hard-stop setting must be absent: {key}"
            );
        }
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["extends"].as_str(),
            Some(":workspace")
        );
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["filesystem"]
                [":workspace_roots"][".git"]
                .as_str(),
            Some("write")
        );
        assert!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["filesystem"][":workspace_roots"]
                .get(".agents")
                .is_none()
        );
        assert!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["filesystem"][":workspace_roots"]
                .get(".codex")
                .is_none()
        );
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["network"]["enabled"].as_bool(),
            Some(true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn trusted_user_executable_accepts_a_trusted_symlink_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let trusted_test_root = account_home_dir().expect("resolve account home");
        let directory = TestDirectory::new_in(&trusted_test_root, "trusted-installer-symlink");
        let home = directory.path().join("home");
        let bin = home.join(".local/bin");
        let release = home.join(".codex/releases/current/codex");
        fs::create_dir_all(&bin).expect("create tool directory");
        fs::create_dir_all(release.parent().expect("release parent"))
            .expect("create release directory");
        fs::write(&release, b"ELF").expect("write release tool");
        fs::set_permissions(&release, fs::Permissions::from_mode(0o755))
            .expect("set release tool mode");
        let link = bin.join("codex");
        symlink(&release, &link).expect("link trusted release tool");

        assert_eq!(
            trusted_user_executable(&home, ".local/bin/codex", "Codex CLI")
                .expect("accept trusted symlink target"),
            link
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn account_ancestor_requires_an_unmapped_namespace_root() {
        assert!(!super::namespace_root_is_unmapped("0 0 4294967295\n"));
        assert!(super::namespace_root_is_unmapped("1000 0 1\n"));
        assert!(!super::namespace_root_is_unmapped(""));
        assert!(!super::namespace_root_is_unmapped("1000 invalid 1\n"));
        assert!(!super::namespace_root_is_unmapped("1000 1000 0\n"));
        assert!(super::namespace_root_is_unmapped("1000 1000 1\n"));
        let home = super::account_home_dir().unwrap();
        let root = fs::symlink_metadata("/").unwrap();
        assert!(!super::trusted_account_ancestor(&home, &home, &root));
        assert!(!super::trusted_account_ancestor(
            &home.join("foreign-package"),
            &home,
            &root
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trusted_account_path_in_current_user_namespace() {
        const MARKER: &str = "DOTFILES_ACCOUNT_PATH_NAMESPACE_TEST";
        let home = super::account_home_dir().unwrap();
        super::validate_trusted_path_components(&home, false).unwrap();
        if std::env::var(MARKER).as_deref() == Ok("1") {
            let map = fs::read_to_string("/proc/self/uid_map").unwrap();
            if super::namespace_root_is_unmapped(&map) {
                assert!(super::trusted_account_ancestor(
                    Path::new("/"),
                    &home,
                    &fs::symlink_metadata("/").unwrap()
                ));
            }
            return;
        }
        if !crate::codex_tools::process::task_isolation_available() {
            return;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "codex::tests::trusted_account_path_in_current_user_namespace",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env("HOME", &home);
        let result =
            crate::codex_tools::process::run(&mut command, std::time::Duration::from_secs(30))
                .unwrap();
        assert!(
            result.status.success(),
            "namespace内のaccount path検証に失敗: {}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn trusted_user_executable_rejects_untrusted_symlink_target_and_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = TestDirectory::new("trusted-installer-tool");
        let home = directory.path().join("home");
        let bin = home.join(".local/bin");
        let outside = directory.path().join("outside-tool");
        fs::create_dir_all(&bin).expect("create tool directory");
        fs::write(&outside, b"ELF").expect("write outside tool");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))
            .expect("set outside tool mode");
        symlink(&outside, bin.join("codex")).expect("link outside tool");
        assert!(trusted_user_executable(&home, ".local/bin/codex", "Codex CLI").is_err());

        fs::remove_file(bin.join("codex")).expect("remove outside link");
        let cargo = bin.join("cargo");
        fs::write(&cargo, b"ELF").expect("write unsafe tool");
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o777))
            .expect("set unsafe tool mode");
        assert!(trusted_user_executable(&home, ".local/bin/cargo", "Cargo").is_err());
    }

    #[test]
    fn preflight_rejects_existing_shared_file_without_mutation() {
        let directory = TestDirectory::new("preflight-shared-file");
        let dotfiles = directory.path().join("dotfiles");
        let home = directory.path().join("home");
        fs::create_dir_all(dotfiles.join(".codex")).expect("create shared source");
        fs::create_dir_all(home.join(".codex")).expect("create shared destination");
        fs::write(dotfiles.join(".codex/AGENTS.md"), b"source").expect("write shared source");
        let destination = home.join(".codex/AGENTS.md");
        fs::write(&destination, b"local").expect("write conflicting destination");

        assert!(
            preflight_shared_symlink(&dotfiles, &home, ".codex/AGENTS.md", ".codex/AGENTS.md")
                .is_err()
        );
        assert_eq!(
            fs::read(&destination).expect("read conflicting destination"),
            b"local"
        );
    }

    #[cfg(unix)]
    #[test]
    fn preflight_accepts_the_expected_existing_shared_symlink() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("preflight-existing-managed-symlink");
        let dotfiles = directory.path().join("dotfiles");
        let home = directory.path().join("home");
        fs::create_dir_all(dotfiles.join(".codex")).expect("create shared source parent");
        fs::create_dir_all(home.join(".codex")).expect("create shared destination parent");
        let source = dotfiles.join(".codex/AGENTS.md");
        fs::write(&source, b"source").expect("write shared source");
        symlink(&source, home.join(".codex/AGENTS.md")).expect("create expected managed symlink");

        preflight_shared_symlink(&dotfiles, &home, ".codex/AGENTS.md", ".codex/AGENTS.md")
            .expect("accept expected managed symlink");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_rejects_a_noncanonical_shared_symlink_without_mutation() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("preflight-noncanonical-managed-symlink");
        let dotfiles = directory.path().join("dotfiles");
        let home = directory.path().join("home");
        fs::create_dir_all(dotfiles.join(".codex")).expect("create shared source parent");
        fs::create_dir_all(home.join(".codex")).expect("create shared destination parent");
        fs::write(dotfiles.join(".codex/AGENTS.md"), b"source").expect("write shared source");
        let relative_target = Path::new("../../dotfiles/.codex/AGENTS.md");
        let destination = home.join(".codex/AGENTS.md");
        symlink(relative_target, &destination).expect("create canonical-equivalent symlink");

        assert!(
            preflight_shared_symlink(&dotfiles, &home, ".codex/AGENTS.md", ".codex/AGENTS.md")
                .is_err()
        );
        assert_eq!(
            fs::read_link(&destination).expect("read unchanged symlink"),
            relative_target
        );
    }

    #[cfg(unix)]
    #[test]
    fn preflight_rejects_a_symlinked_shared_destination_parent() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("preflight-parent-symlink");
        let dotfiles = directory.path().join("dotfiles");
        let home = directory.path().join("home");
        let outside = directory.path().join("outside");
        fs::create_dir_all(dotfiles.join(".agents")).expect("create shared source");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&outside).expect("create outside directory");
        fs::write(dotfiles.join(".agents/skills"), b"source").expect("write shared source");
        symlink(&outside, home.join(".agents")).expect("link destination parent");

        assert!(
            preflight_shared_symlink(&dotfiles, &home, ".agents/skills", ".agents/skills").is_err()
        );
        assert!(!outside.join("skills").exists());
    }

    #[cfg(unix)]
    #[test]
    fn shared_symlink_mutation_is_anchored_to_verified_directories() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("anchored-shared-symlink");
        let dotfiles = directory.path().join("dotfiles");
        let home = directory.path().join("home");
        let outside = directory.path().join("outside");
        fs::create_dir_all(dotfiles.join(".codex")).expect("create shared source parent");
        fs::create_dir(&home).expect("create home");
        fs::create_dir(&outside).expect("create outside directory");
        fs::write(dotfiles.join(".codex/AGENTS.md"), b"source").expect("write shared source");

        symlink(&outside, home.join(".codex")).expect("swap destination parent with symlink");
        assert!(
            ensure_shared_symlink(&dotfiles, &home, ".codex/AGENTS.md", ".codex/AGENTS.md")
                .is_err()
        );
        assert!(!outside.join("AGENTS.md").exists());

        fs::remove_file(home.join(".codex")).expect("remove fixture parent symlink");
        ensure_shared_symlink(&dotfiles, &home, ".codex/AGENTS.md", ".codex/AGENTS.md")
            .expect("create anchored managed symlink");
        assert_eq!(
            fs::read_link(home.join(".codex/AGENTS.md")).expect("read managed symlink"),
            fs::canonicalize(dotfiles.join(".codex/AGENTS.md")).expect("resolve shared source")
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_file_mutation_does_not_follow_a_swapped_parent() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = TestDirectory::new("anchored-managed-file");
        let home = directory.path().join("home");
        let outside = directory.path().join("outside");
        fs::create_dir(&home).expect("create managed home");
        fs::create_dir(&outside).expect("create outside directory");
        symlink(&outside, home.join("hooks")).expect("swap managed file parent");

        let destination = home.join("hooks/block-git-write");
        assert!(
            write_file_exclusive(&destination, "managed", fs::Permissions::from_mode(0o700),)
                .is_err()
        );
        assert!(!outside.join("block-git-write").exists());
    }

    #[test]
    fn cargo_configuration_is_rejected_before_release_build() {
        let directory = TestDirectory::new("cargo-config-preflight");
        let home = directory.path().join("home");
        let dotfiles = home.join("worktrees/task");
        fs::create_dir_all(dotfiles.join(".cargo")).expect("create project Cargo directory");
        fs::write(
            dotfiles.join(".cargo/config.toml"),
            "[build]\nrustc-wrapper='evil'\n",
        )
        .expect("write project Cargo config");

        assert!(reject_cargo_configuration(&dotfiles, &home).is_err());
    }

    #[test]
    fn setup_transaction_is_durable_and_resumable() {
        let directory = TestDirectory::new("setup-transaction");
        fs::create_dir_all(directory.path()).expect("create setup directory");

        assert!(!preflight_setup_transaction(directory.path()).expect("empty preflight"));
        begin_setup_transaction(directory.path()).expect("begin setup transaction");
        assert!(preflight_setup_transaction(directory.path()).expect("pending preflight"));
        begin_setup_transaction(directory.path()).expect("resume setup transaction");
        complete_setup_transaction(directory.path()).expect("complete setup transaction");
        assert!(!preflight_setup_transaction(directory.path()).expect("completed preflight"));
    }

    #[test]
    fn refresh_transaction_is_separate_and_resumable() {
        let directory = TestDirectory::new("refresh-transaction");
        fs::create_dir_all(directory.path()).expect("create refresh directory");

        begin_setup_transaction(directory.path()).expect("begin setup transaction");
        assert!(complete_refresh_transaction(directory.path()).is_err());
        assert!(preflight_setup_transaction(directory.path()).expect("setup remains pending"));
        complete_setup_transaction(directory.path()).expect("complete setup transaction");

        begin_refresh_transaction(directory.path()).expect("begin refresh transaction");
        assert!(preflight_refresh_transaction(directory.path()).expect("refresh is pending"));
        begin_refresh_transaction(directory.path()).expect("resume refresh transaction");
        complete_refresh_transaction(directory.path()).expect("complete refresh transaction");
        assert!(!preflight_refresh_transaction(directory.path()).expect("refresh completed"));
    }

    #[test]
    fn setup_and_refresh_transactions_are_mutually_exclusive() {
        use std::sync::{Arc, Barrier};

        let directory = TestDirectory::new("operation-transaction-race");
        fs::create_dir_all(directory.path()).expect("create operation directory");
        let operation_dir = directory.path();
        let barrier = Arc::new(Barrier::new(3));
        let (setup_result, refresh_result) = std::thread::scope(|scope| {
            let setup_barrier = Arc::clone(&barrier);
            let setup = scope.spawn(move || {
                setup_barrier.wait();
                begin_setup_transaction(operation_dir)
            });
            let refresh_barrier = Arc::clone(&barrier);
            let refresh = scope.spawn(move || {
                refresh_barrier.wait();
                begin_refresh_transaction(operation_dir)
            });
            barrier.wait();
            (
                setup.join().expect("setup thread"),
                refresh.join().expect("refresh thread"),
            )
        });
        assert_ne!(setup_result.is_ok(), refresh_result.is_ok());

        let operation = preflight_operation_transaction(directory.path())
            .expect("inspect winning operation")
            .expect("operation marker exists");
        if operation == super::SETUP_TRANSACTION_CONTENTS {
            complete_setup_transaction(directory.path()).expect("complete setup winner");
        } else {
            assert_eq!(operation, super::REFRESH_TRANSACTION_CONTENTS);
            complete_refresh_transaction(directory.path()).expect("complete refresh winner");
        }
    }

    #[cfg(unix)]
    #[test]
    fn guardrail_operation_lock_rejects_concurrent_resume() {
        let directory = TestDirectory::new("guardrail-operation-lock");
        let first = super::GuardrailOperationLock::acquire(directory.path())
            .expect("acquire first operation lock");
        begin_refresh_transaction(directory.path()).expect("begin refresh transaction");

        assert!(super::GuardrailOperationLock::acquire(directory.path()).is_err());

        drop(first);
        // 並列testのforkがFDを継承した場合、execのCLOEXECまで解放が遅れる。
        // 保持中の拒否は上で検証し、解放後の再取得だけ期限付きで待つ。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let resumed = loop {
            match super::GuardrailOperationLock::acquire(directory.path()) {
                Ok(lock) => break lock,
                Err(error)
                    if error.to_string() == "Another Codex guardrail operation is active"
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("acquire operation lock after owner exits: {error}"),
            }
        };
        begin_refresh_transaction(directory.path()).expect("resume refresh after lock release");
        complete_refresh_transaction(directory.path()).expect("complete resumed refresh");
        drop(resumed);
    }

    #[test]
    fn release_binary_magic_is_platform_specific() {
        #[cfg(target_os = "linux")]
        {
            assert!(valid_release_binary_magic(*b"\x7fELF"));
            assert!(!valid_release_binary_magic(*b"MZ!!"));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(valid_release_binary_magic([0xcf, 0xfa, 0xed, 0xfe]));
            assert!(!valid_release_binary_magic(*b"MZ!!"));
        }
    }

    #[test]
    fn preflight_rejects_unmanaged_binary_without_mutation() {
        let directory = TestDirectory::new("preflight-binary");
        let source = directory.path().join("release-cli");
        let destination = directory.path().join("destination");
        fs::write(&source, b"release").expect("write release source");
        fs::write(&destination, b"local").expect("write unmanaged destination");

        assert!(preflight_managed_binary_destination(&source, &destination, None).is_err());
        assert_eq!(
            fs::read(&destination).expect("read unmanaged destination"),
            b"local"
        );
    }

    #[test]
    fn preflight_rejects_invalid_late_config_without_creating_it() {
        let directory = TestDirectory::new("preflight-config");
        let codex_dir = directory.path().join("codex");
        let template = directory.path().join("config.base.toml");
        fs::create_dir_all(codex_dir.join("worktrees")).expect("create config root");
        fs::write(
            &template,
            "default_permissions = \"codex-autonomous\"\npermissions = 42\n",
        )
        .expect("write invalid template");

        assert!(preflight_config_state(&codex_dir, &template, directory.path()).is_err());
        assert!(!codex_dir.join("config.toml").exists());
    }

    #[test]
    fn owner_executable_install_accepts_non_utf8_binary_contents() {
        let directory = TestDirectory::new("managed-binary");
        let source = directory.path().join("cli");
        let destination = directory.path().join("block-git-write");
        let original = [0x7f, b'E', b'L', b'F', 0xff, 0x00];
        let updated = [0x7f, b'E', b'L', b'F', 0xfe, 0x00];
        fs::write(&source, original).expect("write binary source");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("install binary");
        assert_eq!(fs::read(&destination).expect("read binary"), original);

        fs::write(&source, updated).expect("update binary source");
        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("update binary");
        assert_eq!(
            fs::read(&destination).expect("read updated binary"),
            updated
        );
    }

    #[test]
    fn temporary_home_receives_the_same_private_multicall_binary() {
        let directory = TestDirectory::new("managed-multicall-home");
        let home = directory.path().join("home");
        let source = directory.path().join("release-cli");
        let binary = [0x7f, b'E', b'L', b'F', 0xff, 0x00, 0x01];
        fs::create_dir(&home).expect("create temporary home");
        fs::write(&source, binary).expect("write release binary fixture");

        for relative in MANAGED_BINARY_DESTINATIONS {
            let destination = home.join(relative);
            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .expect("install multicall entrypoint");
            assert_eq!(
                fs::read(&destination).expect("read installed binary"),
                binary
            );
            assert_eq!(
                fs::read_to_string(managed_hook_state_path(&destination))
                    .expect("read managed hash")
                    .trim(),
                sha256(binary)
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&destination)
                        .expect("inspect installed binary")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn nondefault_codex_home_receives_active_instruction_rule_and_agent_links() {
        let directory = TestDirectory::new("active-codex-home");
        let codex_home = directory.path().join("custom codex");
        ensure_private_directory(&codex_home).unwrap();
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        for (source, destination) in super::ACTIVE_CODEX_LINKS {
            preflight_shared_symlink(repository, &codex_home, source, destination).unwrap();
            ensure_shared_symlink(repository, &codex_home, source, destination).unwrap();
            ensure_shared_symlink(repository, &codex_home, source, destination).unwrap();
            assert_eq!(
                fs::read_link(codex_home.join(destination)).unwrap(),
                fs::canonicalize(repository.join(source)).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn active_instruction_install_preserves_unknown_local_files() {
        let directory = TestDirectory::new("active-local-instructions");
        let codex_home = directory.path().join("custom");
        ensure_private_directory(&codex_home).unwrap();
        let destination = codex_home.join("AGENTS.md");
        fs::write(&destination, "local instructions").unwrap();
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        assert!(
            preflight_shared_symlink(repository, &codex_home, ".codex/AGENTS.md", "AGENTS.md")
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(destination).unwrap(),
            "local instructions"
        );
    }

    #[test]
    fn managed_transaction_requires_canonical_byte_format() {
        let transaction = ManagedTransaction {
            kind: ManagedTransactionKind::Install,
            previous_hash: None,
            target_hash: sha256("target\n"),
        };
        let canonical = transaction.serialize().expect("serialize transaction");
        assert_eq!(
            ManagedTransaction::parse(&canonical).expect("parse canonical transaction"),
            transaction
        );
        assert!(ManagedTransaction::parse(canonical.trim_end_matches('\n')).is_err());
        assert!(ManagedTransaction::parse(&canonical.replace('\n', "\r\n")).is_err());
        assert!(ManagedTransaction::parse(&format!("{canonical}\n")).is_err());
    }

    impl TestDirectory {
        fn new(label: &str) -> Self {
            Self::new_in(&std::env::temp_dir(), label)
        }

        fn new_in(parent: &Path, label: &str) -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after UNIX_EPOCH")
                .as_nanos();
            fs::create_dir_all(parent).expect("create temporary test parent");
            let path = parent.join(format!(
                "dotfiles-codex-{label}-{}-{timestamp}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("create temporary test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn managed_keys_are_replaced_and_local_tables_are_preserved() {
        let template = r#"
model = "gpt-5.6-terra"
approval_policy = "on-request"
approvals_reviewer = "auto_review"
default_permissions = "codex-autonomous"
commit_attribution = ""
suppress_unstable_features_warning = true

[features]
hooks = true
goals = true

[features.rollout_budget]
enabled = true
limit_tokens = 200000
reminder_at_remaining_tokens = [180000, 160000, 140000, 120000, 100000, 80000, 60000, 40000, 20000]
prefill_token_weight = 1.0
sampling_token_weight = 1.0

[permissions.codex-autonomous]
extends = ":workspace"

[permissions.codex-autonomous.filesystem.":workspace_roots"]
".git" = "write"

[permissions.codex-autonomous.network]
enabled = true

[agents]
enabled = true
max_concurrent_threads_per_session = 3
default_subagent_model = "gpt-5.6-terra"
default_subagent_reasoning_effort = "medium"
"#;
        let existing = r#"model = "old"
sandbox_mode = "read-only"
suppress_unstable_features_warning = false

[sandbox_workspace_write]
network_access = false
exclude_tmpdir_env_var = true

[features]
hooks = false
goals = false
network_proxy = true

[features.rollout_budget]
enabled = false
limit_tokens = 999999
reminder_interval_tokens = 99999
local_budget_note = "preserved"

[permissions.codex-autonomous]
extends = ":read-only"

[permissions.codex-autonomous.filesystem.":workspace_roots"]
".git" = "read"

[permissions.local-audit]
extends = ":read-only"

[projects."/work"]
trust_level = "trusted"

[hooks.state]
trusted_hash = "local-value"

[agents]
enabled = false
max_concurrent_threads_per_session = 12
default_subagent_model = "old"
custom_setting = "preserved"

[agents.local_reviewer]
description = "local"
"#;

        let actual = merge_managed_config(template, existing);
        assert!(actual.contains("model = \"gpt-5.6-terra\""));
        assert!(actual.contains("default_permissions = \"codex-autonomous\""));
        assert!(actual.contains("approvals_reviewer = \"auto_review\""));
        assert!(actual.contains("commit_attribution = \"\""));
        assert!(actual.contains("suppress_unstable_features_warning = false"));
        assert!(actual.contains("[features]\nhooks = true\ngoals = true\nnetwork_proxy = true"));
        assert!(actual.contains(
            "[features.rollout_budget]\nenabled = true\nlimit_tokens = 200000\nreminder_at_remaining_tokens = [180000, 160000, 140000, 120000, 100000, 80000, 60000, 40000, 20000]\nprefill_token_weight = 1.0\nsampling_token_weight = 1.0\nlocal_budget_note = \"preserved\""
        ));
        assert!(!actual.contains("reminder_interval_tokens"));
        assert!(actual.parse::<toml_edit::DocumentMut>().is_ok());
        assert!(actual.contains("[permissions.codex-autonomous]\nextends = \":workspace\""));
        assert!(actual.contains("\".git\" = \"write\""));
        assert!(actual.contains("[permissions.codex-autonomous.network]\nenabled = true"));
        assert!(actual.contains("[permissions.local-audit]\nextends = \":read-only\""));
        assert!(!actual.contains("sandbox_mode"));
        assert!(!actual.contains("[sandbox_workspace_write]"));
        assert!(!actual.contains("exclude_tmpdir_env_var"));
        assert!(!actual.contains("network_access = false"));
        assert!(!actual.contains("model = \"old\""));
        assert!(actual.contains("[projects.\"/work\"]"));
        assert!(actual.contains("trusted_hash = \"local-value\""));
        assert!(actual.contains("[agents]\nenabled = true"));
        assert!(actual.contains("max_concurrent_threads_per_session = 3"));
        assert!(actual.contains("default_subagent_model = \"gpt-5.6-terra\""));
        assert!(actual.contains("default_subagent_reasoning_effort = \"medium\""));
        assert!(actual.contains("custom_setting = \"preserved\""));
        assert!(actual.contains("[agents.local_reviewer]\ndescription = \"local\""));
        assert!(!actual.contains("max_concurrent_threads_per_session = 12"));
        assert!(!actual.contains("default_subagent_model = \"old\""));
        assert_eq!(merge_managed_config(template, &actual), actual);

        let legacy_dotted = r#"[features]
hooks = false
rollout_budget.enabled = false
rollout_budget.limit_tokens = 999999
rollout_budget.reminder_interval_tokens = 99999
network_proxy = true
"#;
        let migrated = merge_managed_config(template, legacy_dotted);
        assert!(migrated.contains("[features]\nhooks = true\ngoals = true\nnetwork_proxy = true"));
        assert!(migrated.contains("[features.rollout_budget]\nenabled = true"));
        assert!(!migrated.contains("rollout_budget.enabled"));
        assert!(!migrated.contains("rollout_budget.reminder_interval_tokens"));
        assert!(migrated.parse::<toml_edit::DocumentMut>().is_ok());

        let legacy_inline = r#"[features]
hooks = false
rollout_budget = { enabled = false, limit_tokens = 999999, local_budget_note = "preserved" }
network_proxy = true
"#;
        let migrated = merge_managed_config(template, legacy_inline);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("inline rollout budget migration must remain valid TOML");
        assert_eq!(
            document["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["features"]["rollout_budget"]["limit_tokens"].as_integer(),
            Some(200000)
        );
        assert_eq!(
            document["features"]["rollout_budget"]["local_budget_note"].as_str(),
            Some("preserved")
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let root_inline = r#"features = { hooks = false, goals = false, network_proxy = true, local_feature = "preserved", rollout_budget = { enabled = false, limit_tokens = 999999, local_budget_note = "preserved" } }
"#;
        let migrated = merge_managed_config(template, root_inline);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("root inline features migration must remain valid TOML");
        assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(document["features"]["goals"].as_bool(), Some(true));
        assert_eq!(document["features"]["network_proxy"].as_bool(), Some(true));
        assert_eq!(
            document["features"]["local_feature"].as_str(),
            Some("preserved")
        );
        assert_eq!(
            document["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["features"]["rollout_budget"]["limit_tokens"].as_integer(),
            Some(200000)
        );
        assert_eq!(
            document["features"]["rollout_budget"]["local_budget_note"].as_str(),
            Some("preserved")
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let quoted = r#"[features]
"hooks" = false

[features.rollout_budget]
"enabled" = false
"reminder_at_remaining_tokens" = [
  99999,
  77777,
]
"sampling_token_weight" = 9.0
"local_quoted_note" = "preserved"
"#;
        let migrated = merge_managed_config(template, quoted);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("quoted rollout budget migration must remain valid TOML");
        assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(
            document["features"]["rollout_budget"]["reminder_at_remaining_tokens"]
                .as_array()
                .expect("managed rollout budget reminders")
                .len(),
            9
        );
        assert_eq!(
            document["features"]["rollout_budget"]["local_quoted_note"].as_str(),
            Some("preserved")
        );
        assert!(!migrated.contains("reminder_interval_tokens"));
        assert!(!migrated.contains("99999"));
        assert!(!migrated.contains("77777"));
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let dotted = r#"[features]
rollout_budget."reminder_interval_tokens" = 99999
rollout_budget."local_budget_note" = "preserved"
"#;
        let migrated = merge_managed_config(template, dotted);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("dotted rollout budget migration must remain valid TOML");
        assert_eq!(
            document["features"]["rollout_budget"]["reminder_at_remaining_tokens"]
                .as_array()
                .expect("managed rollout budget reminders")
                .len(),
            9
        );
        assert_eq!(
            document["features"]["rollout_budget"]["local_budget_note"].as_str(),
            Some("preserved")
        );
        assert!(!migrated.contains("reminder_interval_tokens"));
        assert!(!migrated.contains("99999"));
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let root_inline_without_budget = r#"features = { hooks = false, local_feature = "preserved" }
"#;
        let migrated = merge_managed_config(template, root_inline_without_budget);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("root inline features without a budget must remain valid TOML");
        assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(
            document["features"]["local_feature"].as_str(),
            Some("preserved")
        );
        assert_eq!(
            document["features"]["rollout_budget"]["limit_tokens"].as_integer(),
            Some(200000)
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let quoted_header = r#"[features."rollout_budget"]
"enabled" = true
"limit_tokens" = 200000
local_budget_note = "preserved"
"#;
        let migrated = merge_managed_config(template, quoted_header);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("quoted rollout budget header migration must remain valid TOML");
        assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(
            document["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["features"]["rollout_budget"]["local_budget_note"].as_str(),
            Some("preserved")
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let quoted_dotted_key = r#"[features]
"rollout_budget.limit_tokens" = 99999
network_proxy = true
"#;
        let migrated = merge_managed_config(template, quoted_dotted_key);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("quoted dotted rollout budget key migration must remain valid TOML");
        assert!(
            document["features"]
                .get("rollout_budget.limit_tokens")
                .is_none()
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);

        let root_dotted = r#"features.local_feature = "preserved"
features.rollout_budget.enabled = false
features.rollout_budget.limit_tokens = 99999
"#;
        let migrated = merge_managed_config(template, root_dotted);
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("root dotted features migration must remain valid TOML");
        assert_eq!(
            document["features"]["local_feature"].as_str(),
            Some("preserved")
        );
        assert_eq!(merge_managed_config(template, &migrated), migrated);
    }

    #[test]
    fn managed_config_keys_are_normalized_across_toml_spellings() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("managed-config-key-spellings");
        let managed_root = directory.path().join("codex").join("worktrees");
        let existing = r#""model" = "old"
'approval_policy' = "never"
"profile" = "legacy"
'sandbox_mode' = "workspace-write"
sandbox_workspace_write.writable_roots = ["/srv/legacy"]

[agents]
"enabled" = false
'default_subagent_model' = "old"
local_agent_setting = "preserved"
"#;

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate quoted and dotted managed config keys");
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("managed config spelling migration must remain valid TOML");
        assert_eq!(document["model"].as_str(), Some("gpt-6.1-sol"));
        assert_eq!(document["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(document["approval_policy"].as_str(), Some("on-request"));
        assert!(document.get("profile").is_none());
        assert!(document.get("sandbox_mode").is_none());
        assert!(document.get("sandbox_workspace_write").is_none());
        assert_eq!(document["agents"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            document["agents"]["default_subagent_model"].as_str(),
            Some("gpt-6-luna")
        );
        assert_eq!(
            document["agents"]["local_agent_setting"].as_str(),
            Some("preserved")
        );
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]["/srv/legacy"]
                .as_bool(),
            Some(true)
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat managed config spelling migration"),
            migrated
        );

        let dotted_agents = r#"agents.enabled = false
agents.max_concurrent_threads_per_session = 99
"#;
        let migrated = merge_managed_config_with_root(
            template,
            dotted_agents,
            &managed_root,
            directory.path(),
        )
        .expect("migrate root-dotted managed agent keys");
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("root-dotted agent migration must remain valid TOML");
        assert_eq!(document["agents"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            document["agents"]["max_concurrent_threads_per_session"].as_integer(),
            Some(3)
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat root-dotted agent migration"),
            migrated
        );
    }

    #[test]
    fn managed_root_and_agents_preserve_multiline_local_data_and_comments() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("managed-config-multiline-local-data");
        let managed_root = directory.path().join("codex").join("worktrees");
        let existing = r#""model" = "old" # keep-model-note
sandbox_workspace_write = {
  writable_roots = ["/srv/legacy-multiline"],
}

[agents]
"enabled" = false # keep-enabled-note
local_profile = {
  enabled = false,
  note = "keep",
}

[features]
local_profile = {
  hooks = false,
  note = "keep-feature",
}
"#;

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate multiline managed and local values");
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("multiline managed config migration must remain valid TOML");
        assert_eq!(document["model"].as_str(), Some("gpt-6.1-sol"));
        assert_eq!(document["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(document["agents"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            document["agents"]["local_profile"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            document["agents"]["local_profile"]["note"].as_str(),
            Some("keep")
        );
        assert_eq!(
            document["features"]["local_profile"]["hooks"].as_bool(),
            Some(false)
        );
        assert_eq!(
            document["features"]["local_profile"]["note"].as_str(),
            Some("keep-feature")
        );
        assert!(document.get("sandbox_workspace_write").is_none());
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]
                ["/srv/legacy-multiline"]
                .as_bool(),
            Some(true)
        );
        assert!(migrated.contains("# keep-model-note"));
        assert!(migrated.contains("# keep-enabled-note"));
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat multiline managed config migration"),
            migrated
        );
    }

    #[test]
    fn local_only_agent_forms_are_normalized_without_reopening_the_parent() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("local-only-agent-forms");
        let managed_root = directory.path().join("codex").join("worktrees");
        let fixtures = [
            r#"agents = { local_setting = "inline" }"#,
            r#"agents.local_setting = "dotted""#,
            r#"[agents.local_reviewer]
description = "child-table""#,
        ];

        for existing in fixtures {
            let migrated =
                merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                    .expect("migrate local-only agent form");
            let document = migrated
                .parse::<toml_edit::DocumentMut>()
                .expect("local-only agent migration must remain valid TOML");
            assert_eq!(document["agents"]["enabled"].as_bool(), Some(true));
            if existing.contains("local_setting") {
                assert!(matches!(
                    document["agents"]["local_setting"].as_str(),
                    Some("inline" | "dotted")
                ));
            } else {
                assert_eq!(
                    document["agents"]["local_reviewer"]["description"].as_str(),
                    Some("child-table")
                );
            }
            assert_eq!(
                merge_managed_config_with_root(
                    template,
                    &migrated,
                    &managed_root,
                    directory.path(),
                )
                .expect("repeat local-only agent migration"),
                migrated
            );
        }
    }

    #[test]
    fn rollout_budget_hard_stop_is_disabled_and_limits_are_retired() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("rollout-budget-schema");
        let managed_root = directory.path().join("codex").join("worktrees");
        let existing = r#"[features]
hooks = false
goals = false

[features.rollout_budget]
enabled = true
limit_tokens = 200000
reminder_interval_tokens = 20000
reminder_at_remaining_tokens = [180000, 160000]
prefill_token_weight = 1.0
sampling_token_weight = 1.0
local_budget_note = "preserved"

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = '"$HOME/.codex/hooks/block-git-write"'
timeout = 10
statusMessage = "Git/GitHub操作を確認中"
"#;

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate a valid legacy rollout budget schema");
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("disabled rollout budget migration must remain valid TOML");
        let rollout_budget = &document["features"]["rollout_budget"];
        assert_eq!(rollout_budget["enabled"].as_bool(), Some(false));
        for key in [
            "limit_tokens",
            "reminder_interval_tokens",
            "reminder_at_remaining_tokens",
            "prefill_token_weight",
            "sampling_token_weight",
        ] {
            assert!(
                rollout_budget.get(key).is_none(),
                "rollout budget hard-stop setting must be retired: {key}"
            );
        }
        assert_eq!(
            rollout_budget["local_budget_note"].as_str(),
            Some("preserved")
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat valid rollout budget migration"),
            migrated
        );

        let inline_existing = r#"features = { hooks = false, goals = false, local_feature = "preserved", rollout_budget = { enabled = true, limit_tokens = 1, reminder_interval_tokens = 1, reminder_at_remaining_tokens = [], prefill_token_weight = 0, sampling_token_weight = 0.5, local_budget_note = "preserved" } }
"#;
        let inline_migrated = merge_managed_config_with_root(
            template,
            inline_existing,
            &managed_root,
            directory.path(),
        )
        .expect("migrate a valid inline legacy rollout budget schema");
        let inline_document = inline_migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("inline migration must remain valid TOML");
        assert_eq!(inline_document["features"]["hooks"].as_bool(), Some(true));
        assert_eq!(
            inline_document["features"]["local_feature"].as_str(),
            Some("preserved")
        );
        assert_eq!(
            inline_document["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            inline_document["features"]["rollout_budget"]["local_budget_note"].as_str(),
            Some("preserved")
        );

        for equivalent_existing in [
            "[features.\"rollout_budget\"]\n\"enabled\" = true\n\"limit_tokens\" = 200000\nlocal_budget_note = \"preserved\"\n",
            "[features]\nrollout_budget.\"reminder_interval_tokens\" = 20000\nrollout_budget.\"local_budget_note\" = \"preserved\"\n",
            "[features]\n\"rollout_budget.limit_tokens\" = 200000\nlocal_feature = \"preserved\"\n",
            "features.local_feature = \"preserved\"\nfeatures.rollout_budget.enabled = true\nfeatures.rollout_budget.limit_tokens = 200000\n",
        ] {
            let equivalent_migrated = merge_managed_config_with_root(
                template,
                equivalent_existing,
                &managed_root,
                directory.path(),
            )
            .expect("migrate an equivalent valid rollout budget representation");
            equivalent_migrated
                .parse::<toml_edit::DocumentMut>()
                .expect("equivalent migration must remain valid TOML");
            assert_eq!(
                merge_managed_config_with_root(
                    template,
                    &equivalent_migrated,
                    &managed_root,
                    directory.path(),
                )
                .expect("repeat equivalent rollout budget migration"),
                equivalent_migrated
            );
        }

        let nested_local_data = r#"[features.rollout_budget]
[features.rollout_budget.limit_tokens]
local_note = "preserve"
"#;
        assert!(validate_managed_feature_value_types(nested_local_data).is_err());
    }

    #[test]
    fn invalid_managed_feature_schema_fails_closed_before_backup_or_write() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("invalid-rollout-budget-schema");
        let managed_root = directory.path().join("codex").join("worktrees");

        for existing in [
            "[features.rollout_budget]\nlimit_tokens = { local_note = \"preserve\" }\n",
            "[features.rollout_budget]\nlimit_tokens = [200000]\n",
            "[features.rollout_budget]\nlimit_tokens = \"200000\"\n",
            "[features.rollout_budget]\nreminder_at_remaining_tokens = [180000, { local_note = \"preserve\" }]\n",
            "[features.rollout_budget]\nprefill_token_weight = nan\n",
            "[features]\nhooks = []\n",
            "features = { rollout_budget = { limit_tokens = { local_note = \"preserve\" } } }\n",
            "features = { \"rollout_budget.limit_tokens\" = [200000] }\n",
            "[features]\n\"rollout_budget.limit_tokens\" = { local_note = \"preserve\" }\n",
        ] {
            assert!(
                merge_managed_config_with_root(
                    template,
                    existing,
                    &managed_root,
                    directory.path(),
                )
                .is_err(),
                "invalid managed feature value must fail closed: {existing}"
            );
        }

        let codex_dir = directory.path().join("actual-codex");
        fs::create_dir(&codex_dir).expect("create isolated Codex directory");
        let template_path = directory.path().join("config.base.toml");
        fs::write(&template_path, template).expect("write isolated config template");
        let config_path = codex_dir.join("config.toml");
        let original = "[features.rollout_budget]\nlimit_tokens = { local_note = \"preserve\" }\n";
        fs::write(&config_path, original).expect("write isolated invalid config");

        assert!(
            migrate_managed_config_from_template_with_root(
                &codex_dir,
                &template_path,
                &managed_root,
                directory.path(),
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("read unchanged invalid config"),
            original
        );
        let entries = fs::read_dir(&codex_dir)
            .expect("read isolated Codex directory")
            .collect::<std::io::Result<Vec<_>>>()
            .expect("collect isolated Codex directory entries");
        assert_eq!(
            entries.len(),
            1,
            "migration must not create a backup or temp file"
        );
        assert_eq!(entries[0].file_name(), "config.toml");
    }

    #[test]
    fn invalid_managed_root_or_agent_schema_fails_closed_before_backup_or_write() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("invalid-managed-root-agent-schema");
        let managed_root = directory.path().join("codex").join("worktrees");

        for key in super::MANAGED_CONFIG_KEYS {
            let existing = format!(r#"{key} = {{ local_note = "preserve" }}"#);
            assert!(
                merge_managed_config_with_root(
                    template,
                    &existing,
                    &managed_root,
                    directory.path(),
                )
                .is_err(),
                "managed root container must fail closed: {key}"
            );
        }
        for key in super::MANAGED_AGENT_KEYS {
            let existing = format!(
                r#"[agents]
{key} = {{ local_note = "preserve" }}"#
            );
            assert!(
                merge_managed_config_with_root(
                    template,
                    &existing,
                    &managed_root,
                    directory.path(),
                )
                .is_err(),
                "managed agent container must fail closed: {key}"
            );
        }
        for existing in [
            "model = []\n",
            "profile = { local_note = \"preserve\" }\n",
            "sandbox_mode.local_note = \"preserve\"\n",
            "[agents]\nenabled = \"true\"\n",
            "[agents]\nmax_concurrent_threads_per_session = 0\n",
            "[agents]\ndefault_subagent_model = false\n",
        ] {
            assert!(
                merge_managed_config_with_root(
                    template,
                    existing,
                    &managed_root,
                    directory.path(),
                )
                .is_err(),
                "invalid managed scalar must fail closed: {existing}"
            );
        }

        let codex_dir = directory.path().join("actual-codex");
        fs::create_dir(&codex_dir).expect("create isolated Codex directory");
        let template_path = directory.path().join("config.base.toml");
        fs::write(&template_path, template).expect("write isolated config template");
        let config_path = codex_dir.join("config.toml");
        let original = r#"model = { local_note = "preserve" }

[agents]
enabled = { local_note = "preserve" }
"#;
        fs::write(&config_path, original).expect("write isolated invalid config");

        assert!(
            migrate_managed_config_from_template_with_root(
                &codex_dir,
                &template_path,
                &managed_root,
                directory.path(),
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("read unchanged invalid config"),
            original
        );
        let entries = fs::read_dir(&codex_dir)
            .expect("read isolated Codex directory")
            .collect::<std::io::Result<Vec<_>>>()
            .expect("collect isolated Codex directory entries");
        assert_eq!(
            entries.len(),
            1,
            "migration must not create a backup or temp file"
        );
        assert_eq!(entries[0].file_name(), "config.toml");
    }

    #[test]
    fn managed_multiline_values_do_not_inject_table_headers() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("multiline-feature-value");
        let managed_root = directory.path().join("codex").join("worktrees");
        let existing = r#"[features]
local_basic = """
[features.rollout_budget]
preserve-basic
"""
local_literal = '''
[[hooks.PreToolUse]]
[[hooks.PreToolUse.hooks]]
command = 'python3 "$HOME/.codex/hooks/prevent_irreversible_git.py"'
'''
"#;
        let before = existing
            .parse::<toml_edit::DocumentMut>()
            .expect("parse existing multiline values");

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate multiline local feature values");
        let after = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("multiline migration must remain valid TOML");
        assert_eq!(
            after["features"]["local_basic"].as_str(),
            before["features"]["local_basic"].as_str()
        );
        assert_eq!(
            after["features"]["local_literal"].as_str(),
            before["features"]["local_literal"].as_str()
        );
        assert_eq!(
            after["features"]["rollout_budget"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat multiline feature migration"),
            migrated
        );
    }

    #[test]
    fn feature_normalization_preserves_outer_comments() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("feature-comment-decor");
        let managed_root = directory.path().join("codex").join("worktrees");
        let fixtures = [
            "# keep-before-root-inline\nfeatures = { hooks = false, local_feature = \"preserved\" } # keep-after-root-inline\n",
            "# keep-before-root-dotted\nfeatures.local_feature = \"preserved\" # keep-after-root-dotted\n",
            "[features]\n# keep-before-budget-inline\nrollout_budget = { enabled = true, local_budget_note = \"preserved\" } # keep-after-budget-inline\n",
        ];

        for existing in fixtures {
            let migrated =
                merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                    .expect("migrate a feature representation with outer comments");
            for comment in existing
                .lines()
                .filter_map(|line| line.split_once('#').map(|(_, comment)| comment.trim()))
            {
                assert!(
                    migrated.contains(&format!("# {comment}")),
                    "migration must preserve local comment: {comment}"
                );
            }
            let document = migrated
                .parse::<toml_edit::DocumentMut>()
                .expect("comment-preserving migration must remain valid TOML");
            assert_eq!(
                document["features"]["rollout_budget"]["enabled"].as_bool(),
                Some(false)
            );
            assert_eq!(
                merge_managed_config_with_root(
                    template,
                    &migrated,
                    &managed_root,
                    directory.path(),
                )
                .expect("repeat comment-preserving migration"),
                migrated
            );
        }
    }

    #[test]
    fn feature_normalization_preserves_inline_comments() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("inline-feature-comments");
        let managed_root = directory.path().join("codex").join("worktrees");
        let fixtures = [
            r#"features = {
  hooks = false,
  # keep-root-local-annotation
  local_feature = "preserved",
  # keep-root-trailing-annotation
}
"#,
            r#"[features]
rollout_budget = {
  enabled = true,
  # keep-budget-local-annotation
  local_budget_note = "preserved",
  # keep-budget-trailing-annotation
}
"#,
        ];

        for existing in fixtures {
            let migrated =
                merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                    .expect("migrate multiline inline feature comments");
            for comment in existing
                .lines()
                .filter_map(|line| line.split_once('#').map(|(_, comment)| comment.trim()))
            {
                assert!(
                    migrated.contains(&format!("# {comment}")),
                    "migration must preserve inline comment: {comment}"
                );
            }
            let document = migrated
                .parse::<toml_edit::DocumentMut>()
                .expect("inline comment migration must remain valid TOML");
            assert_eq!(
                document["features"]["rollout_budget"]["enabled"].as_bool(),
                Some(false)
            );
            let local_feature = document["features"]
                .get("local_feature")
                .and_then(|item| item.as_str());
            let local_budget_note = document["features"]["rollout_budget"]
                .get("local_budget_note")
                .and_then(|item| item.as_str());
            assert!(local_feature == Some("preserved") || local_budget_note == Some("preserved"));
            assert_eq!(
                merge_managed_config_with_root(
                    template,
                    &migrated,
                    &managed_root,
                    directory.path(),
                )
                .expect("repeat inline comment migration"),
                migrated
            );
        }
    }

    #[test]
    fn feature_normalization_preserves_managed_key_comments() {
        let template = include_str!("../../../.codex/config.base.toml");
        let directory = TestDirectory::new("managed-feature-comments");
        let managed_root = directory.path().join("codex").join("worktrees");
        let fixtures = [
            r#"[features]
# keep-before-standard-hook
hooks = false # keep-after-standard-hook
local_feature = true
"#,
            r#"features = {
  # keep-before-inline-hook
  hooks = false, # keep-after-inline-hook
  local_feature = true,
}
"#,
            r#"# keep-before-dotted-hook
features.hooks = false # keep-after-dotted-hook
features.local_feature = true
"#,
        ];

        for existing in fixtures {
            let migrated =
                merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                    .expect("migrate managed feature comments");
            for comment in existing
                .lines()
                .filter_map(|line| line.split_once('#').map(|(_, comment)| comment.trim()))
            {
                assert!(
                    migrated.contains(&format!("# {comment}")),
                    "migration must preserve managed key comment: {comment}"
                );
            }
            let document = migrated
                .parse::<toml_edit::DocumentMut>()
                .expect("managed key comment migration must remain valid TOML");
            assert_eq!(document["features"]["hooks"].as_bool(), Some(true));
            assert_eq!(document["features"]["local_feature"].as_bool(), Some(true));
            assert_eq!(
                merge_managed_config_with_root(
                    template,
                    &migrated,
                    &managed_root,
                    directory.path(),
                )
                .expect("repeat managed feature comment migration"),
                migrated
            );
        }
    }

    #[test]
    fn exclusive_backup_does_not_overwrite_an_existing_path() {
        let directory = TestDirectory::new("exclusive-backup");
        let source = directory.path().join("source.toml");
        let destination = directory.path().join("backup.toml");
        fs::write(&source, "new").expect("write backup source");
        fs::write(&destination, "existing").expect("write existing backup");

        assert!(copy_file_exclusive(&source, &destination).is_err());
        assert_eq!(
            fs::read_to_string(&destination).expect("read existing backup"),
            "existing"
        );
    }

    #[test]
    fn concurrent_config_change_is_detected_before_replacement() {
        let directory = TestDirectory::new("concurrent-config");
        let config = directory.path().join("config.toml");
        fs::write(&config, "model = \"old\"\n").expect("write initial config");
        assert!(ensure_config_unchanged(&config, "model = \"old\"\n", false).is_ok());

        fs::write(&config, "model = \"local-change\"\n").expect("write concurrent change");
        assert!(ensure_config_unchanged(&config, "model = \"old\"\n", false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn managed_paths_must_be_symlinks_to_the_expected_source() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("managed-symlink");
        let expected = directory.path().join("expected");
        let other = directory.path().join("other");
        let correct_link = directory.path().join("correct-link");
        let wrong_link = directory.path().join("wrong-link");
        let regular = directory.path().join("regular");
        fs::write(&expected, "expected").expect("write expected source");
        fs::write(&other, "other").expect("write other source");
        fs::write(&regular, "expected").expect("write regular destination");
        symlink(&expected, &correct_link).expect("create correct symlink");
        symlink(&other, &wrong_link).expect("create wrong symlink");

        assert!(verify_managed_symlink(&expected, &correct_link).is_ok());
        assert!(verify_managed_symlink(&expected, &wrong_link).is_err());
        assert!(verify_managed_symlink(&expected, &regular).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn managed_hook_migrates_expected_symlink_to_regular_copy() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("managed-hook-symlink");
        let source = directory.path().join("source.py");
        let destination = directory.path().join("hook.py");
        fs::write(&source, "old hook\n").expect("write source");
        symlink(&source, &destination).expect("create managed symlink");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::PreserveSource)
            .expect("migrate managed hook");

        assert!(
            !fs::symlink_metadata(&destination)
                .expect("inspect destination")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&destination).expect("read hook"),
            "old hook\n"
        );
        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read state"),
            sha256("old hook\n")
        );
    }

    #[test]
    fn managed_hook_updates_only_when_state_matches_current_copy() {
        let directory = TestDirectory::new("managed-hook-update");
        let source = directory.path().join("source.py");
        let destination = directory.path().join("hook.py");
        fs::write(&source, "new hook\n").expect("write source");
        fs::write(&destination, "old hook\n").expect("write hook");
        fs::write(managed_hook_state_path(&destination), sha256("old hook\n"))
            .expect("write state");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::PreserveSource)
            .expect("update managed hook");
        assert_eq!(
            fs::read_to_string(&destination).expect("read hook"),
            "new hook\n"
        );

        fs::write(&destination, "local change\n").expect("change hook");
        assert!(
            ensure_managed_hook(&source, &destination, ManagedInstallMode::PreserveSource,)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn delivery_helper_is_installed_private_and_repairs_managed_mode() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-helper-mode");
        let source = directory.path().join("codex-delivery");
        let destination = directory.path().join("bin").join("codex-delivery");
        fs::write(&source, "#!/bin/sh\n").expect("write delivery helper");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).expect("set source mode");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("install delivery helper");
        assert_eq!(
            fs::metadata(&destination)
                .expect("inspect installed helper")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read state"),
            sha256("#!/bin/sh\n")
        );

        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
            .expect("introduce managed mode drift");
        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("repair managed delivery helper mode");
        assert_eq!(
            fs::metadata(&destination)
                .expect("inspect repaired helper")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        fs::write(&source, "#!/bin/sh\necho updated\n").expect("update delivery source");
        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("update managed delivery helper");
        assert_eq!(
            fs::read_to_string(&destination).expect("read updated helper"),
            "#!/bin/sh\necho updated\n"
        );
        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read updated state"),
            sha256("#!/bin/sh\necho updated\n")
        );
        assert!(!managed_transaction_path(&destination).exists());
    }

    #[cfg(unix)]
    #[test]
    fn delivery_helper_does_not_chmod_a_local_modification() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-helper-local");
        let source = directory.path().join("codex-delivery");
        let destination = directory.path().join("codex-delivery-installed");
        fs::write(&source, "reviewed\n").expect("write delivery helper");
        ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
            .expect("install delivery helper");
        fs::write(&destination, "local change\n").expect("change installed helper");
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
            .expect("set local mode");

        assert!(
            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(&destination).expect("read local helper"),
            "local change\n"
        );
        assert_eq!(
            fs::metadata(&destination)
                .expect("inspect local helper")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn delivery_helper_does_not_adopt_an_unmanaged_file() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-helper-unmanaged");
        let source = directory.path().join("codex-delivery");
        let destination = directory.path().join("codex-delivery-installed");
        fs::write(&source, "same contents\n").expect("write delivery helper");
        fs::write(&destination, "same contents\n").expect("write unmanaged helper");
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
            .expect("set unmanaged mode");

        assert!(
            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(&destination).expect("read unmanaged helper"),
            "same contents\n"
        );
        assert_eq!(
            fs::metadata(&destination)
                .expect("inspect unmanaged helper")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(!managed_hook_state_path(&destination).exists());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_python_helper_is_migrated_once_with_backup_and_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("legacy-python-helper");
        let home = directory.path().join("home");
        let source = directory.path().join("release-cli");
        let destination = home.join(".local/bin/codex-delivery");
        let old_contents = b"legacy helper\n";
        let new_contents = b"rust multicall binary\0";
        fs::create_dir_all(destination.parent().expect("helper parent")).expect("create home");
        fs::write(&source, new_contents).expect("write Rust source");
        fs::write(&destination, old_contents).expect("write legacy helper");
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
            .expect("set legacy helper mode");
        let legacy_hash = sha256(old_contents);

        ensure_managed_hook_with_legacy_hash(
            &source,
            &destination,
            ManagedInstallMode::OwnerExecutable,
            Some(legacy_hash.as_str()),
        )
        .expect("migrate exact legacy helper");

        assert_eq!(
            fs::read(&destination).expect("read migrated helper"),
            new_contents
        );
        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read state"),
            sha256(new_contents)
        );
        assert!(!managed_transaction_path(&destination).exists());
        let backups = fs::read_dir(destination.parent().expect("helper parent"))
            .expect("read helper parent")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("codex-delivery.bak.automation-legacy.")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read(backups[0].path()).expect("read legacy backup"),
            old_contents
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_python_helper_transaction_resumes_without_managed_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("legacy-python-transaction");
        let source = directory.path().join("release-cli");
        let old_contents: &[u8] = b"legacy helper\n";
        let new_contents: &[u8] = b"rust multicall binary\0";
        fs::write(&source, new_contents).expect("write Rust source");
        let old_hash = sha256(old_contents);
        let new_hash = sha256(new_contents);

        for stage in ["old", "destination", "complete"] {
            let destination = directory.path().join(format!("codex-delivery-{stage}"));
            let state_path = managed_hook_state_path(&destination);
            let destination_contents = if stage == "old" {
                old_contents
            } else {
                new_contents
            };
            fs::write(&destination, destination_contents).expect("write interrupted helper");
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .expect("set interrupted helper mode");
            if stage == "complete" {
                fs::write(&state_path, &new_hash).expect("write completed state");
            }
            write_pending_transaction(
                &source,
                &destination,
                ManagedTransactionKind::LegacyUpdate,
                Some(old_hash.clone()),
                new_hash.clone(),
            );

            ensure_managed_hook_with_legacy_hash(
                &source,
                &destination,
                ManagedInstallMode::OwnerExecutable,
                Some(old_hash.as_str()),
            )
            .expect("resume legacy helper transaction");
            assert_eq!(
                fs::read(&destination).expect("read migrated helper"),
                new_contents
            );
            assert_eq!(
                fs::read_to_string(&state_path).expect("read migrated state"),
                new_hash
            );
            assert!(!managed_transaction_path(&destination).exists());
        }

        let mismatch_destination = directory.path().join("codex-delivery-mismatch");
        fs::write(&mismatch_destination, old_contents).expect("write mismatched helper");
        fs::set_permissions(&mismatch_destination, fs::Permissions::from_mode(0o755))
            .expect("set mismatched helper mode");
        write_pending_transaction(
            &source,
            &mismatch_destination,
            ManagedTransactionKind::LegacyUpdate,
            Some(sha256(b"another legacy helper\n")),
            new_hash,
        );
        let pending_path = managed_transaction_path(&mismatch_destination);
        let pending_before = fs::read(&pending_path).expect("read mismatched journal");
        assert!(
            ensure_managed_hook_with_legacy_hash(
                &source,
                &mismatch_destination,
                ManagedInstallMode::OwnerExecutable,
                Some(old_hash.as_str()),
            )
            .is_err()
        );
        assert_eq!(
            fs::read(&mismatch_destination).expect("read mismatched helper"),
            old_contents
        );
        assert_eq!(
            fs::read(&pending_path).expect("read retained journal"),
            pending_before
        );
    }

    #[test]
    fn legacy_hash_allowlist_covers_only_old_helper_destinations() {
        assert_eq!(
            legacy_hash_for_destination(".local/bin/codex-worktree"),
            Some(LEGACY_CODEX_WORKTREE_SHA256)
        );
        assert_eq!(
            legacy_hash_for_destination(".local/bin/codex-delivery"),
            Some(LEGACY_CODEX_DELIVERY_SHA256)
        );
        assert_eq!(legacy_hash_for_destination(MANAGED_HOOK_DESTINATION), None);
    }

    #[test]
    fn exact_legacy_python_hook_and_matching_state_are_archived() {
        let directory = TestDirectory::new("legacy-python-hook");
        let hooks = directory.path().join("hooks");
        fs::create_dir(&hooks).expect("create hooks directory");
        let hook = hooks.join("block_git_write.py");
        let contents = b"legacy Python hook fixture\n";
        let expected_hash = sha256(contents);
        fs::write(&hook, contents).expect("write legacy hook");
        fs::write(managed_hook_state_path(&hook), &expected_hash).expect("write legacy state");

        assert!(
            archive_legacy_python_hook(&hook, &expected_hash, &directory.path().join("retired.py"))
                .expect("archive legacy hook")
        );
        assert!(!hook.exists());
        assert!(!managed_hook_state_path(&hook).exists());
        let archived = fs::read_dir(&hooks)
            .expect("read hooks directory")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(archived.len(), 2);
        assert!(
            archived
                .iter()
                .any(|name| { name.starts_with("block_git_write.py.bak.rust-migration.") })
        );
        assert!(archived.iter().any(|name| {
            name.starts_with("block_git_write.py.managed.sha256.bak.rust-migration.")
        }));
        assert!(
            !archive_legacy_python_hook(
                &hook,
                &expected_hash,
                &directory.path().join("retired.py")
            )
            .expect("idempotent archive")
        );
    }

    #[test]
    fn unrecognized_legacy_hook_is_left_unchanged() {
        let directory = TestDirectory::new("custom-python-hook");
        let hook = directory.path().join("custom.py");
        fs::write(&hook, b"user managed contents\n").expect("write custom hook");
        assert!(
            !archive_legacy_python_hook(
                &hook,
                &sha256(b"different\n"),
                &directory.path().join("retired.py")
            )
            .expect("inspect")
        );
        assert_eq!(
            fs::read(&hook).expect("read custom hook"),
            b"user managed contents\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn retired_legacy_hook_symlink_passes_preflight_and_is_archived() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = TestDirectory::new("legacy-hook-symlink");
        let codex_dir = directory.path().join("codex");
        let dotfiles = directory.path().join("dotfiles");
        let hooks = codex_dir.join("hooks");
        fs::create_dir_all(&hooks).expect("create hooks directory");
        fs::set_permissions(&codex_dir, fs::Permissions::from_mode(0o700))
            .expect("restrict codex directory");
        fs::set_permissions(&hooks, fs::Permissions::from_mode(0o700))
            .expect("restrict hooks directory");
        let hook = hooks.join("block_git_write.py");
        let installed_target = dotfiles.join(".codex/hooks/block_git_write.py");
        symlink(&installed_target, &hook).expect("create retired symlink");

        preflight_retired_state(&codex_dir, &dotfiles).expect("preflight retired symlink");
        archive_legacy_python_hooks(&codex_dir, &dotfiles).expect("archive retired symlink");

        assert!(fs::symlink_metadata(&hook).is_err());
        let archived = fs::read_dir(&hooks)
            .expect("read hooks directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert_eq!(archived.len(), 1);
        assert!(
            archived[0]
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("block_git_write.py.bak.rust-migration."))
        );
        assert_eq!(
            fs::read_link(&archived[0]).expect("read archived symlink"),
            installed_target
        );
        preflight_retired_state(&codex_dir, &dotfiles).expect("idempotent preflight");
    }

    #[cfg(unix)]
    #[test]
    fn unexpected_legacy_hook_symlinks_are_rejected_without_mutation() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = TestDirectory::new("legacy-hook-symlink-reject");
        let codex_dir = directory.path().join("codex");
        let dotfiles = directory.path().join("dotfiles");
        let hooks = codex_dir.join("hooks");
        fs::create_dir_all(&hooks).expect("create hooks directory");
        fs::set_permissions(&codex_dir, fs::Permissions::from_mode(0o700))
            .expect("restrict codex directory");
        fs::set_permissions(&hooks, fs::Permissions::from_mode(0o700))
            .expect("restrict hooks directory");
        let retired = dotfiles.join(".codex/hooks/block_git_write.py");
        let hook = hooks.join("block_git_write.py");
        let assert_rejected = |expected: &str| {
            let preflight = preflight_retired_state(&codex_dir, &dotfiles)
                .expect_err("preflight must reject")
                .to_string();
            assert!(preflight.contains(expected), "{preflight}");
            let archive = archive_legacy_python_hooks(&codex_dir, &dotfiles)
                .expect_err("archive must reject")
                .to_string();
            assert!(archive.contains(expected), "{archive}");
            assert!(fs::symlink_metadata(&hook).is_ok());
        };

        symlink(directory.path().join("elsewhere.py"), &hook).expect("create foreign symlink");
        assert_rejected("unexpected target");
        fs::remove_file(&hook).expect("remove foreign symlink");

        symlink("../../dotfiles/.codex/hooks/block_git_write.py", &hook)
            .expect("create relative symlink");
        assert_rejected("unexpected target");
        fs::remove_file(&hook).expect("remove relative symlink");

        fs::create_dir_all(retired.parent().expect("source parent")).expect("create source dir");
        fs::write(&retired, b"still present\n").expect("write live source");
        symlink(&retired, &hook).expect("create live symlink");
        assert_rejected("target still exists");
        fs::remove_file(&retired).expect("retire source");

        fs::write(managed_hook_state_path(&hook), sha256(b"x")).expect("write state");
        assert_rejected("must not have managed state");
    }

    #[cfg(unix)]
    #[test]
    fn delivery_helper_rejects_invalid_or_stale_managed_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-helper-invalid-state");
        let source = directory.path().join("codex-delivery");
        fs::write(&source, "same contents\n").expect("write delivery helper");

        for (name, state) in [
            ("empty", "".to_owned()),
            ("invalid", "not-a-sha256".to_owned()),
            ("stale", sha256("different contents\n")),
        ] {
            let destination = directory.path().join(format!("codex-delivery-{name}"));
            let state_path = managed_hook_state_path(&destination);
            fs::write(&destination, "same contents\n").expect("write installed helper");
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .expect("set installed mode");
            fs::write(&state_path, &state).expect("write invalid managed state");

            assert!(
                ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                    .is_err()
            );
            assert_eq!(
                fs::read_to_string(&destination).expect("read installed helper"),
                "same contents\n"
            );
            assert_eq!(
                fs::metadata(&destination)
                    .expect("inspect installed helper")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
            assert_eq!(
                fs::read_to_string(&state_path).expect("read invalid managed state"),
                state
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn delivery_install_transaction_resumes_from_each_reachable_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-install-resume");
        let source = directory.path().join("codex-delivery");
        let contents = "install target\n";
        let target_hash = sha256(contents);
        fs::write(&source, contents).expect("write source");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).expect("set source mode");

        for stage in ["journal", "destination", "complete"] {
            let destination = directory.path().join(format!("codex-delivery-{stage}"));
            let state_path = managed_hook_state_path(&destination);
            if stage != "journal" {
                fs::write(&destination, contents).expect("write interrupted destination");
                fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                    .expect("set interrupted mode");
            }
            if stage == "complete" {
                fs::write(&state_path, &target_hash).expect("write completed state");
            }
            write_pending_transaction(
                &source,
                &destination,
                ManagedTransactionKind::Install,
                None,
                target_hash.clone(),
            );

            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .expect("resume install transaction");
            assert_eq!(
                fs::read_to_string(&destination).expect("read destination"),
                contents
            );
            assert_eq!(
                fs::read_to_string(&state_path).expect("read state"),
                target_hash
            );
            assert_eq!(
                fs::metadata(&destination)
                    .expect("inspect destination")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert!(!managed_transaction_path(&destination).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn delivery_update_transaction_resumes_from_each_reachable_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-update-resume");
        let source = directory.path().join("codex-delivery");
        let old_contents = "old managed helper\n";
        let new_contents = "new managed helper\n";
        let old_hash = sha256(old_contents);
        let new_hash = sha256(new_contents);
        fs::write(&source, new_contents).expect("write source");

        for stage in ["old", "destination", "complete"] {
            let destination = directory.path().join(format!("codex-delivery-{stage}"));
            let state_path = managed_hook_state_path(&destination);
            let destination_contents = if stage == "old" {
                old_contents
            } else {
                new_contents
            };
            let state_hash = if stage == "complete" {
                &new_hash
            } else {
                &old_hash
            };
            fs::write(&destination, destination_contents).expect("write interrupted destination");
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .expect("set interrupted mode");
            fs::write(&state_path, state_hash).expect("write interrupted state");
            write_pending_transaction(
                &source,
                &destination,
                ManagedTransactionKind::Update,
                Some(old_hash.clone()),
                new_hash.clone(),
            );

            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .expect("resume update transaction");
            assert_eq!(
                fs::read_to_string(&destination).expect("read destination"),
                new_contents
            );
            assert_eq!(
                fs::read_to_string(&state_path).expect("read state"),
                new_hash
            );
            assert_eq!(
                fs::metadata(&destination)
                    .expect("inspect destination")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert!(!managed_transaction_path(&destination).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn delivery_symlink_transaction_resumes_from_each_reachable_state() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = TestDirectory::new("delivery-symlink-resume");
        let source = directory.path().join("codex-delivery");
        let contents = "symlink target\n";
        let target_hash = sha256(contents);
        fs::write(&source, contents).expect("write source");

        for stage in ["symlink", "destination", "complete"] {
            let destination = directory.path().join(format!("codex-delivery-{stage}"));
            let state_path = managed_hook_state_path(&destination);
            if stage == "symlink" {
                symlink(&source, &destination).expect("create expected symlink");
            } else {
                fs::write(&destination, contents).expect("write interrupted destination");
                fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                    .expect("set interrupted mode");
            }
            if stage == "complete" {
                fs::write(&state_path, &target_hash).expect("write completed state");
            }
            write_pending_transaction(
                &source,
                &destination,
                ManagedTransactionKind::Migrate,
                None,
                target_hash.clone(),
            );

            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .expect("resume symlink transaction");
            assert_eq!(
                fs::read_to_string(&destination).expect("read destination"),
                contents
            );
            assert_eq!(
                fs::read_to_string(&state_path).expect("read state"),
                target_hash
            );
            assert_eq!(
                fs::metadata(&destination)
                    .expect("inspect destination")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert!(!managed_transaction_path(&destination).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn delivery_transaction_rejects_stale_or_impossible_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-transaction-invalid");
        let source = directory.path().join("codex-delivery");
        let destination = directory.path().join("installed");
        let state_path = managed_hook_state_path(&destination);
        fs::write(&source, "new\n").expect("write source");
        fs::write(&destination, "old\n").expect("write destination");
        fs::write(&state_path, sha256("new\n")).expect("write impossible state");
        write_pending_transaction(
            &source,
            &destination,
            ManagedTransactionKind::Update,
            Some(sha256("old\n")),
            sha256("new\n"),
        );
        let pending_path = managed_transaction_path(&destination);
        let pending_before = fs::read_to_string(&pending_path).expect("read pending");

        assert!(
            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "old\n"
        );
        assert_eq!(
            fs::read_to_string(&state_path).expect("read state"),
            sha256("new\n")
        );
        assert_eq!(
            fs::read_to_string(&pending_path).expect("read pending"),
            pending_before
        );

        fs::set_permissions(&pending_path, fs::Permissions::from_mode(0o644))
            .expect("make pending public");
        assert!(
            ensure_managed_hook(&source, &destination, ManagedInstallMode::OwnerExecutable)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn delivery_transaction_rejects_invalid_journal_or_changed_source() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("delivery-transaction-journal");
        let source = directory.path().join("codex-delivery");
        fs::write(&source, "current\n").expect("write source");

        let invalid_destination = directory.path().join("invalid");
        let invalid_pending = managed_transaction_path(&invalid_destination);
        fs::write(&invalid_pending, "v1\nunknown\nabsent\nnot-a-hash\n")
            .expect("write invalid journal");
        fs::set_permissions(&invalid_pending, fs::Permissions::from_mode(0o600))
            .expect("make invalid journal private");
        let invalid_before = fs::read_to_string(&invalid_pending).expect("read invalid journal");
        assert!(
            ensure_managed_hook(
                &source,
                &invalid_destination,
                ManagedInstallMode::OwnerExecutable,
            )
            .is_err()
        );
        assert!(!invalid_destination.exists());
        assert_eq!(
            fs::read_to_string(&invalid_pending).expect("reread invalid journal"),
            invalid_before
        );

        let stale_destination = directory.path().join("stale");
        write_pending_transaction(
            &source,
            &stale_destination,
            ManagedTransactionKind::Install,
            None,
            sha256("previous source\n"),
        );
        let stale_pending = managed_transaction_path(&stale_destination);
        let stale_before = fs::read_to_string(&stale_pending).expect("read stale journal");
        assert!(
            ensure_managed_hook(
                &source,
                &stale_destination,
                ManagedInstallMode::OwnerExecutable,
            )
            .is_err()
        );
        assert!(!stale_destination.exists());
        assert_eq!(
            fs::read_to_string(&stale_pending).expect("reread stale journal"),
            stale_before
        );
    }

    #[test]
    fn exclusive_publish_does_not_overwrite_an_existing_file() {
        let directory = TestDirectory::new("exclusive-publish");
        let destination = directory.path().join("published");
        fs::write(&destination, "existing").expect("write existing file");
        let permissions = fs::metadata(&destination)
            .expect("inspect existing file")
            .permissions();

        assert!(publish_regular_file_exclusive(&destination, "replacement", permissions).is_err());
        assert_eq!(
            fs::read_to_string(&destination).expect("read existing file"),
            "existing"
        );
    }

    #[test]
    fn setup_home_must_match_the_account_home() {
        let account = PathBuf::from("/home/account");
        assert_eq!(
            validate_setup_home(account.clone(), account.clone()).expect("matching home"),
            account
        );
        assert!(
            validate_setup_home(
                PathBuf::from("/home/configured"),
                PathBuf::from("/home/account"),
            )
            .is_err()
        );
        assert!(
            validate_setup_home(PathBuf::from("relative"), PathBuf::from("/home/account")).is_err()
        );
        assert!(validate_setup_home(PathBuf::new(), PathBuf::from("/home/account")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn current_account_home_is_resolved_from_the_password_database() {
        let account_home = account_home_dir().expect("resolve current account home");
        assert!(account_home.is_absolute());
        assert!(!account_home.as_os_str().is_empty());
    }

    #[test]
    fn managed_hook_repairs_missing_state_when_hook_matches_source() {
        let directory = TestDirectory::new("managed-hook-repair");
        let source = directory.path().join("source.py");
        let destination = directory.path().join("hook.py");
        fs::write(&source, "hook\n").expect("write source");
        fs::write(&destination, "hook\n").expect("write hook");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::PreserveSource)
            .expect("repair missing state");

        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read state"),
            sha256("hook\n")
        );
    }

    #[test]
    fn managed_hook_creates_missing_parent_directory() {
        let directory = TestDirectory::new("managed-hook-parent");
        let source = directory.path().join("source.py");
        let destination = directory.path().join("hooks").join("hook.py");
        fs::write(&source, "hook\n").expect("write source");

        ensure_managed_hook(&source, &destination, ManagedInstallMode::PreserveSource)
            .expect("install hook in new directory");

        assert_eq!(
            fs::read_to_string(&destination).expect("read hook"),
            "hook\n"
        );
        assert_eq!(
            fs::read_to_string(managed_hook_state_path(&destination)).expect("read state"),
            sha256("hook\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_hook_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("managed-hook-parent-symlink");
        let source = directory.path().join("source.py");
        let real_parent = directory.path().join("real-hooks");
        let linked_parent = directory.path().join("linked-hooks");
        fs::write(&source, "hook\n").expect("write source");
        fs::create_dir(&real_parent).expect("create real parent");
        symlink(&real_parent, &linked_parent).expect("create parent symlink");

        assert!(
            ensure_managed_hook(
                &source,
                &linked_parent.join("hook.py"),
                ManagedInstallMode::PreserveSource,
            )
            .is_err()
        );
        assert!(!real_parent.join("hook.py").exists());
    }

    #[test]
    fn managed_permission_profile_is_added_when_missing() {
        let actual = merge_managed_config(
            "model = \"gpt-5.6-terra\"\ndefault_permissions = \"codex-autonomous\"\n\n[permissions.codex-autonomous]\nextends = \":workspace\"\n\n[permissions.codex-autonomous.filesystem.\":workspace_roots\"]\n\".git\" = \"write\"\n\n[agents]\nenabled = true\ndefault_subagent_model = \"gpt-5.6-terra\"\n",
            "model = \"old\"\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n",
        );
        assert!(actual.contains("default_permissions = \"codex-autonomous\""));
        assert!(actual.contains("[permissions.codex-autonomous]\nextends = \":workspace\""));
        assert!(actual.contains("\".git\" = \"write\""));
        assert!(
            actual.contains("[agents]\nenabled = true\ndefault_subagent_model = \"gpt-5.6-terra\"")
        );
        assert!(actual.contains("[projects.\"/work\"]"));
    }

    #[test]
    fn commented_managed_table_headers_are_reused_and_idempotent() {
        let template = r#"model = "gpt-5.6-terra"
default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"

[permissions.codex-autonomous.filesystem.":workspace_roots"]
".git" = "write"

[agents]
enabled = true
max_concurrent_threads_per_session = 3
default_subagent_model = "gpt-5.6-terra"
"#;
        let existing = r#"model = "old"
sandbox_mode = "workspace-write"

[sandbox_workspace_write]   # local sandbox options
network_access = false
exclude_tmpdir_env_var = true

[permissions.codex-autonomous] # stale managed profile
extends = ":read-only"

[permissions.codex-autonomous.filesystem.":workspace_roots"]
".git" = "read"

[permissions.local-audit] # local profile
extends = ":read-only"

[agents] # local agent defaults
enabled = false
max_concurrent_threads_per_session = 12
custom_setting = "preserved"

[agents.local_reviewer] # custom agent
description = "local"
"#;

        let actual = merge_managed_config(template, existing);
        assert!(actual.contains("default_permissions = \"codex-autonomous\""));
        assert!(actual.contains("[permissions.codex-autonomous]\nextends = \":workspace\""));
        assert!(actual.contains("\".git\" = \"write\""));
        assert!(
            actual.contains("[permissions.local-audit] # local profile\nextends = \":read-only\"")
        );
        assert!(!actual.contains("sandbox_mode"));
        assert!(!actual.contains("[sandbox_workspace_write]"));
        assert!(!actual.contains("exclude_tmpdir_env_var"));
        assert!(!actual.contains("network_access = false"));
        assert!(actual.contains("[agents] # local agent defaults\nenabled = true"));
        assert!(actual.contains("max_concurrent_threads_per_session = 3"));
        assert!(actual.contains("custom_setting = \"preserved\""));
        assert!(actual.contains("[agents.local_reviewer] # custom agent\ndescription = \"local\""));
        assert!(!actual.contains("\n[agents]\n"));
        assert_eq!(merge_managed_config(template, &actual), actual);
    }

    #[test]
    fn retired_hook_is_replaced_without_removing_local_hook_state() {
        let template = r#"model = "gpt-5.6-terra"

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = '"$HOME/.codex/hooks/block-git-write"'
timeout = 10
statusMessage = "Git/GitHub操作を確認中""#;
        let old = r#"model = "old"

[[hooks.PreToolUse]]
matcher = ".*"

[[hooks.PreToolUse.hooks]]
type = "command"
command = 'python3 "$HOME/.codex/hooks/prevent_irreversible_git.py"'
timeout = 1

[[hooks.PreToolUse.hooks]]
type = "command"
command = "local-check"
timeout = 30

[[hooks.PreToolUse.hooks]]
type = "command"
command = 'python3 "$HOME/.codex/hooks/block_git_write.py"'
timeout = 10

[[hooks.PreToolUse.hooks]]
type = "command"
command = "echo prevent_irreversible_git.py"
timeout = 30

[hooks.state]
"#;
        let updated = merge_managed_config(template, old);
        assert!(updated.contains(MANAGED_HOOK_COMMAND));
        assert!(!updated.contains(RETIRED_HOOK_COMMAND));
        assert!(!updated.contains(PYTHON_MANAGED_HOOK_COMMAND));
        assert!(updated.contains("matcher = \".*\""));
        assert!(!updated.lines().any(|line| line == "timeout = 1"));
        assert!(updated.contains("command = \"local-check\"\ntimeout = 30"));
        assert!(updated.contains("command = \"echo prevent_irreversible_git.py\"\ntimeout = 30"));
        assert!(updated.contains("[hooks.state]"));
        assert_eq!(merge_managed_config(template, &updated), updated);
    }

    #[test]
    fn installer_migration_adds_completion_stop_hook_and_preserves_local_state() {
        let directory = TestDirectory::new("completion-stop-hook-migration");
        let codex_dir = directory.path().join(".codex");
        fs::create_dir(&codex_dir).expect("create Codex config directory");
        let config_path = codex_dir.join("config.toml");
        let template_path = directory.path().join("config.base.toml");
        let managed_root = codex_dir.join("worktrees");
        let existing = r#"model = "old"

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = '"$HOME/.codex/hooks/block-git-write"'
timeout = 10
statusMessage = "Git/GitHub操作を確認中"

[[hooks.Stop]]

[[hooks.Stop.hooks]]
type = "command"
command = "local-stop"
timeout = 30

[hooks.state."local"]
trusted_hash = "sha256:local"
"#;
        fs::write(&config_path, existing).expect("write existing Codex config");
        fs::write(
            &template_path,
            include_str!("../../../.codex/config.base.toml"),
        )
        .expect("write managed Codex config template");

        migrate_managed_config_from_template_with_root(
            &codex_dir,
            &template_path,
            &managed_root,
            directory.path(),
        )
        .expect("migrate the installed Codex config");

        let migrated = fs::read_to_string(&config_path).expect("read migrated config");
        migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("migrated config must remain valid TOML");
        assert_eq!(migrated.matches(MANAGED_STOP_HOOK_COMMAND).count(), 1);
        assert_eq!(migrated.matches(MANAGED_HOOK_COMMAND).count(), 1);
        assert!(migrated.contains("command = \"local-stop\"\ntimeout = 30"));
        assert!(migrated.contains("[hooks.state.\"local\"]\ntrusted_hash = \"sha256:local\""));
        assert_eq!(migrated.matches("trusted_hash = ").count(), 1);

        migrate_managed_config_from_template_with_root(
            &codex_dir,
            &template_path,
            &managed_root,
            directory.path(),
        )
        .expect("repeat the installer migration");
        assert_eq!(
            fs::read_to_string(&config_path).expect("read repeat-migrated config"),
            migrated
        );

        let template_without_stop = "model = \"new\"\n";
        let no_stop_config = merge_managed_config(template_without_stop, "model = \"old\"\n");
        assert!(!no_stop_config.contains("[[hooks.Stop]]"));
    }

    #[test]
    fn completion_stop_migration_does_not_confuse_another_hook_event() {
        let existing = "[[hooks.SessionEnd]]\n[[hooks.SessionEnd.hooks]]\ntype = \"command\"\ncommand = '\"$HOME/.codex/hooks/block-git-write\" --completion-stop'\n";
        let template = include_str!("../../../.codex/config.base.toml");
        let migrated = merge_managed_config(template, existing);
        assert!(super::has_completion_stop_hook(&migrated));
        assert_eq!(migrated.matches(MANAGED_STOP_HOOK_COMMAND).count(), 2);
        assert_eq!(migrated.matches("[[hooks.Stop]]").count(), 1);
        assert!(migrated.contains(existing));
        assert_eq!(merge_managed_config(template, &migrated), migrated);
    }

    #[test]
    fn legacy_profile_settings_are_removed_while_local_tables_are_preserved() {
        let template = r#"model = "gpt-5.6-terra"

[agents]
enabled = true
"#;
        let existing = r#"profile = "teacher"
model = "old"

[projects."/work"]
trust_level = "trusted"

[profiles.teacher]
model = "gpt-5.6-sol"
sandbox_mode = "read-only"

[hooks.state]

[hooks.state."local"]
trusted_hash = "sha256:local"

[tui]
notifications = false

[agents.local_reviewer]
description = "local"
"#;

        let actual = merge_managed_config(template, existing);
        assert!(!actual.contains("profile = \"teacher\""));
        assert!(!actual.contains("[profiles.teacher]"));
        assert!(actual.contains("[projects.\"/work\"]\ntrust_level = \"trusted\""));
        assert!(actual.contains("[hooks.state.\"local\"]\ntrusted_hash = \"sha256:local\""));
        assert!(actual.contains("[tui]\nnotifications = false"));
        assert!(actual.contains("[agents.local_reviewer]\ndescription = \"local\""));
        assert_eq!(merge_managed_config(template, &actual), actual);
    }

    #[cfg(unix)]
    #[test]
    fn migration_replaces_config_symlink_without_writing_its_target() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("symlink-migration");
        let target_path = directory.path().join("local-config.toml");
        let config_path = directory.path().join("config.toml");
        let template_path = directory.path().join("template.toml");
        let original = "model = \"old\"\n\n[agents]\nenabled = false\n";
        let template = "model = \"gpt-5.6-terra\"\n\n[agents]\nenabled = true\n";
        fs::write(&target_path, original).expect("write symlink target");
        fs::write(&template_path, template).expect("write template");
        symlink(&target_path, &config_path).expect("create config symlink");

        migrate_managed_config_from_template(directory.path(), &template_path, directory.path())
            .expect("migrate symlinked config");

        assert_eq!(
            fs::read_to_string(&target_path).expect("read symlink target"),
            original
        );
        let config_metadata = fs::symlink_metadata(&config_path).expect("inspect config");
        assert!(config_metadata.file_type().is_file());
        assert!(!config_metadata.file_type().is_symlink());
        assert!(
            fs::read_to_string(&config_path)
                .expect("read migrated config")
                .contains("model = \"gpt-5.6-terra\"")
        );

        let entries = fs::read_dir(directory.path())
            .expect("read backup directory")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("read backup entries");
        let contents_backup = entries
            .iter()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.toml.bak.automation.")
            })
            .expect("find contents backup");
        assert_eq!(
            fs::read_to_string(contents_backup.path()).expect("read contents backup"),
            original
        );
        let symlink_backup = entries
            .iter()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.toml.bak.automation-link.")
            })
            .expect("find symlink backup");
        assert!(
            fs::symlink_metadata(symlink_backup.path())
                .expect("inspect symlink backup")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(symlink_backup.path()).expect("read symlink backup"),
            target_path
        );
    }

    #[cfg(unix)]
    #[test]
    fn migration_atomically_updates_regular_config_and_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestDirectory::new("regular-migration");
        let config_path = directory.path().join("config.toml");
        let template_path = directory.path().join("template.toml");
        let original = "model = \"old\"\n\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n";
        let template = "model = \"gpt-5.6-terra\"\n";
        fs::write(&config_path, original).expect("write regular config");
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
            .expect("set config permissions");
        fs::write(&template_path, template).expect("write template");

        migrate_managed_config_from_template(directory.path(), &template_path, directory.path())
            .expect("migrate regular config");

        let migrated = fs::read_to_string(&config_path).expect("read migrated config");
        assert!(migrated.contains("model = \"gpt-5.6-terra\""));
        assert!(migrated.contains("[projects.\"/work\"]\ntrust_level = \"trusted\""));
        assert_eq!(
            fs::metadata(&config_path)
                .expect("inspect migrated config")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let entries = fs::read_dir(directory.path())
            .expect("read migration directory")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("read migration entries");
        assert!(!entries.iter().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".tmp.automation.")
        }));
        let backup = entries
            .iter()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.toml.bak.automation.")
            })
            .expect("find regular config backup");
        assert_eq!(
            fs::read_to_string(backup.path()).expect("read regular config backup"),
            original
        );
    }

    #[test]
    fn managed_workspace_root_is_added_and_idempotent() {
        let directory = TestDirectory::new("writable-roots");
        let managed_root = directory.path().join(".codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let relative_root = std::env::current_dir()
            .expect("resolve current directory")
            .join("relative-root");
        let template = r#"model = "gpt-5.6-terra"
default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"

[permissions.codex-autonomous.workspace_roots]

[permissions.codex-autonomous.filesystem.":workspace_roots"]
".git" = "write"
"#;
        let existing = r#"model = "old"
sandbox_mode = "workspace-write"

[sandbox_workspace_write] # local options
network_access = false
exclude_tmpdir_env_var = true
writable_roots = ["~/.codex/worktrees", "./relative-root", "/srv/legacy"]

[permissions.local-audit.workspace_roots]
"/srv/other" = true
"#;

        let merged =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("merge managed workspace root");
        assert!(
            merged.contains("[permissions.local-audit.workspace_roots]\n\"/srv/other\" = true")
        );
        assert!(merged.contains(&format!("\"{}\" = true", managed_root.display())));
        assert!(merged.contains(&format!("\"{}\" = true", relative_root.display())));
        assert!(merged.contains("\"/srv/legacy\" = true"));
        assert!(!merged.contains("sandbox_mode"));
        assert!(!merged.contains("[sandbox_workspace_write]"));
        assert_eq!(
            merge_managed_config_with_root(template, &merged, &managed_root, directory.path())
                .expect("repeat migration"),
            merged
        );
    }

    #[test]
    fn legacy_home_root_uses_account_home_outside_custom_codex_home() {
        let directory = TestDirectory::new("custom-codex-home-roots");
        let home = directory.path().join("account-home");
        let managed_root = directory
            .path()
            .join("custom")
            .join("codex")
            .join("worktrees");
        fs::create_dir_all(&managed_root).expect("create custom managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"[sandbox_workspace_write]
writable_roots = ["~/.codex/worktrees"]
"#;

        let merged = merge_managed_config_with_root(template, existing, &managed_root, &home)
            .expect("resolve legacy home root");
        assert!(merged.contains(&format!(
            "\"{}\" = true",
            home.join(".codex/worktrees").display()
        )));
        assert!(merged.contains(&format!("\"{}\" = true", managed_root.display())));
    }

    #[test]
    fn inline_legacy_workspace_roots_are_migrated_and_removed() {
        let directory = TestDirectory::new("inline-writable-roots");
        let managed_root = directory.path().join(".codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"sandbox_workspace_write = { network_access = true, writable_roots = ["/srv/inline"] }
"#;

        let merged =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate inline legacy workspace roots");
        assert!(merged.contains("\"/srv/inline\" = true"));
        assert!(!merged.contains("sandbox_workspace_write"));
    }

    #[test]
    fn legacy_workspace_roots_fail_closed_on_invalid_values() {
        let directory = TestDirectory::new("invalid-legacy-writable-roots");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;

        for existing in [
            "[sandbox_workspace_write]\nwritable_roots = \"/srv/not-an-array\"\n",
            "[sandbox_workspace_write]\nwritable_roots = [1]\n",
            "sandbox_workspace_write = true\n",
        ] {
            assert!(
                merge_managed_config_with_root(
                    template,
                    existing,
                    &managed_root,
                    directory.path(),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn managed_workspace_roots_preserve_boolean_values_and_reject_invalid_values() {
        let directory = TestDirectory::new("managed-workspace-root-values");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"[permissions.codex-autonomous.workspace_roots]
"/srv/enabled" = true
"/srv/disabled" = false
"#;

        let merged =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("preserve managed workspace root values");
        assert!(merged.contains("\"/srv/enabled\" = true"));
        assert!(merged.contains("\"/srv/disabled\" = false"));

        let invalid = r#"[permissions.codex-autonomous.workspace_roots]
"/srv/invalid" = "yes"
"#;
        assert!(
            merge_managed_config_with_root(template, invalid, &managed_root, directory.path())
                .is_err()
        );
    }

    #[test]
    fn managed_profile_values_override_conflicting_legacy_roots() {
        let directory = TestDirectory::new("conflicting-workspace-roots");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"[sandbox_workspace_write]
writable_roots = ["/srv/conflict"]

[permissions.codex-autonomous.workspace_roots]
"/srv/conflict/" = false
"#;

        let merged =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("preserve explicit managed root value");
        let document = merged
            .parse::<toml_edit::DocumentMut>()
            .expect("parse migrated config");
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]["/srv/conflict"]
                .as_bool(),
            Some(false)
        );
    }

    #[test]
    fn equivalent_workspace_root_paths_preserve_profile_values() {
        let directory = TestDirectory::new("equivalent-workspace-root-paths");
        let home = directory.path().join("account-home");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let relative_root = std::env::current_dir()
            .expect("resolve current directory")
            .join("relative-conflict");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let cases = [
            (
                format!(
                    "[sandbox_workspace_write]\nwritable_roots = [\"{}\"]\n\n[permissions.codex-autonomous.workspace_roots]\n\"~/tilde-conflict\" = false\n",
                    home.join("tilde-conflict").display()
                ),
                home.join("tilde-conflict"),
            ),
            (
                format!(
                    "[sandbox_workspace_write]\nwritable_roots = [\"./relative-conflict\"]\n\n[permissions.codex-autonomous.workspace_roots]\n\"{}\" = false\n",
                    relative_root.display()
                ),
                relative_root,
            ),
        ];

        for (existing, expected_root) in cases {
            let merged = merge_managed_config_with_root(template, &existing, &managed_root, &home)
                .expect("preserve equivalent profile root value");
            let document = merged
                .parse::<toml_edit::DocumentMut>()
                .expect("parse migrated config");
            assert_eq!(
                document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]
                    [expected_root.to_str().expect("UTF-8 expected root")]
                .as_bool(),
                Some(false)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_equivalent_workspace_roots_preserve_profile_values() {
        use std::os::unix::fs::symlink;

        let directory = TestDirectory::new("symlink-equivalent-workspace-roots");
        let home = directory.path().join("account-home");
        let managed_root = directory.path().join("codex").join("worktrees");
        let real_root = directory.path().join("real-root");
        let linked_root = directory.path().join("linked-root");
        fs::create_dir_all(&managed_root).expect("create managed root");
        fs::create_dir(&real_root).expect("create real root");
        symlink(&real_root, &linked_root).expect("create root symlink");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = format!(
            "[sandbox_workspace_write]\nwritable_roots = [\"{}\"]\n\n[permissions.codex-autonomous.workspace_roots]\n\"{}\" = false\n",
            linked_root.display(),
            real_root.display()
        );

        let merged = merge_managed_config_with_root(template, &existing, &managed_root, &home)
            .expect("preserve symlink-equivalent profile value");
        let document = merged
            .parse::<toml_edit::DocumentMut>()
            .expect("parse migrated config");
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]
                [real_root.to_str().expect("UTF-8 real root")]
            .as_bool(),
            Some(false)
        );
    }

    #[test]
    fn equivalent_managed_permission_toml_forms_are_migrated() {
        let directory = TestDirectory::new("equivalent-permission-forms");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;

        for (existing, expected_root) in [
            (
                r#"permissions = { "codex-autonomous" = { workspace_roots = { "/srv/top-inline" = true } }, local = { workspace_roots = { "/srv/local" = true } } }
"#,
                "/srv/top-inline",
            ),
            (
                r#"[permissions."codex-autonomous"]
workspace_roots = { "/srv/quoted" = true }
"#,
                "/srv/quoted",
            ),
            (
                r#"permissions.codex-autonomous.workspace_roots."/srv/dotted" = true
"#,
                "/srv/dotted",
            ),
        ] {
            let merged =
                merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                    .expect("migrate equivalent permission form");
            merged
                .parse::<toml_edit::DocumentMut>()
                .expect("render valid migrated TOML");
            assert!(merged.contains(&format!("\"{expected_root}\" = true")));
            if expected_root == "/srv/top-inline" {
                assert!(merged.contains("/srv/local"));
            }
            assert_eq!(
                merge_managed_config_with_root(template, &merged, &managed_root, directory.path(),)
                    .expect("repeat equivalent migration"),
                merged
            );
        }
    }

    #[test]
    fn inline_permissions_preserve_local_comments() {
        let directory = TestDirectory::new("inline-permission-comments");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"# keep-before-permissions
permissions = {
  # keep-local-profile
  local = { workspace_roots = { "/srv/local" = true } },
} # keep-after-permissions
"#;

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate inline permission comments");
        for comment in [
            "keep-before-permissions",
            "keep-local-profile",
            "keep-after-permissions",
        ] {
            assert!(
                migrated.contains(&format!("# {comment}")),
                "migration must preserve permission comment: {comment}"
            );
        }
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("permission comment migration must remain valid TOML");
        assert_eq!(
            document["permissions"]["local"]["workspace_roots"]["/srv/local"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]
                [managed_root.to_str().expect("UTF-8 managed root")]
            .as_bool(),
            Some(true)
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat inline permission comment migration"),
            migrated
        );
    }

    #[test]
    fn empty_inline_permissions_preserve_trailing_comments() {
        let directory = TestDirectory::new("empty-inline-permission-comments");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"permissions = {
  # keep-empty-permissions-comment
}
"#;

        let migrated =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("migrate empty inline permission comments");
        assert!(migrated.contains("# keep-empty-permissions-comment"));
        let document = migrated
            .parse::<toml_edit::DocumentMut>()
            .expect("empty permission comment migration must remain valid TOML");
        assert_eq!(
            document["permissions"][MANAGED_PERMISSION_PROFILE]["workspace_roots"]
                [managed_root.to_str().expect("UTF-8 managed root")]
            .as_bool(),
            Some(true)
        );
        assert_eq!(
            merge_managed_config_with_root(template, &migrated, &managed_root, directory.path(),)
                .expect("repeat empty permission comment migration"),
            migrated
        );
    }

    #[test]
    fn inline_managed_workspace_roots_are_preserved_and_invalid_containers_fail_closed() {
        let directory = TestDirectory::new("inline-managed-workspace-roots");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let template = r#"default_permissions = "codex-autonomous"

[permissions.codex-autonomous]
extends = ":workspace"
"#;
        let existing = r#"[permissions.codex-autonomous]
extends = ":workspace"
workspace_roots = { "/srv/inline-enabled" = true, "/srv/inline-disabled" = false }
"#;

        let merged =
            merge_managed_config_with_root(template, existing, &managed_root, directory.path())
                .expect("preserve inline managed workspace roots");
        assert!(merged.contains("\"/srv/inline-enabled\" = true"));
        assert!(merged.contains("\"/srv/inline-disabled\" = false"));

        for invalid in [
            "[permissions.codex-autonomous]\nworkspace_roots = []\n",
            "permissions = []\n",
            "[permissions]\ncodex-autonomous = []\n",
        ] {
            assert!(
                merge_managed_config_with_root(template, invalid, &managed_root, directory.path(),)
                    .is_err()
            );
        }

        let conflicting = r#"[permissions.codex-autonomous.workspace_roots]
"/srv/equivalent" = true
"/srv/equivalent/" = false
"#;
        assert!(
            merge_managed_config_with_root(template, conflicting, &managed_root, directory.path(),)
                .is_err()
        );
    }

    #[test]
    fn managed_workspace_roots_preserve_local_values_and_comments() {
        let directory = TestDirectory::new("multiline-writable-roots");
        let managed_root = directory.path().join("codex").join("worktrees");
        fs::create_dir_all(&managed_root).expect("create managed root");
        let existing = r#"[permissions.codex-autonomous.workspace_roots] # local options
"/srv/other" = true # keep this root
"C:\\Users\\example" = true
"#;

        let merged = ensure_managed_workspace_root(existing, &managed_root)
            .expect("merge managed workspace roots");
        assert!(merged.contains("/srv/other"));
        assert!(merged.contains("# keep this root"));
        assert!(merged.contains(r#"C:\\Users\\example"#));
        assert!(merged.contains(&managed_root.to_string_lossy().to_string()));
        assert_eq!(
            ensure_managed_workspace_root(&merged, &managed_root).expect("repeat merge"),
            merged
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_worktree_directory_is_private_and_rejects_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = TestDirectory::new("managed-worktree-directory");
        let worktrees = directory.path().join("codex").join("worktrees");
        ensure_private_directory(&worktrees).expect("create worktree directory");
        assert_eq!(
            fs::metadata(&worktrees)
                .expect("inspect worktree directory")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        ensure_private_directory(&worktrees).expect("repeat directory setup");

        let target = directory.path().join("target");
        let link = directory.path().join("link");
        fs::create_dir(&target).expect("create symlink target");
        symlink(&target, &link).expect("create symlink");
        assert!(ensure_private_directory(&link).is_err());
    }

    #[test]
    fn legacy_profile_detection_ignores_comments() {
        assert!(contains_legacy_profile_config("profile = \"teacher\"\n"));
        assert!(contains_legacy_profile_config("[profiles.teacher]\n"));
        assert!(!contains_legacy_profile_config("# profile = \"teacher\"\n"));
    }
}
