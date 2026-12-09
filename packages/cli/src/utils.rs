use anyhow::{Context, Result};
use std::env;
use std::fs;
use std::process::Command;

/// Create symbolic link to "~/.config/nvim"
pub fn create_symlink(source: &str, destination: &str) -> Result<()> {
    let dotfiles_path = env::current_dir().context("Failed to get current directory")?;
    let source_path = dotfiles_path.join(source);

    let home_path = home::home_dir().context("Failed to get home directory")?;
    let destination_path = home_path.join(destination);

    println!("- Source: {}", source_path.display());
    println!("- Destination: {}", destination_path.display());

    if let Some(parent) = destination_path.parent()
        && !parent.exists()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent directory: {}", parent.display()))?;
    }

    if destination_path.exists() || destination_path.symlink_metadata().is_ok() {
        if let Ok(existing_target) = fs::read_link(&destination_path)
            && existing_target == source_path
        {
            println!("symbolic link already exists and is correct. Skipping.");
            return Ok(());
        };
        println!(
            "Destination path '{}' already exists. Please back it up or remove it first.",
            destination_path.display()
        );
        return Ok(());
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&source_path, &destination_path).with_context(|| {
            format!(
                "Failed to create symbolic link from {} to {}",
                source_path.display(),
                destination_path.display()
            )
        })?;
        println!("Successfully created symbolic link.");
    }
    // #[cfg(not(unix))]
    // {
    //     println!("Symbolic link creation is supported on Unix-like(WSL, Linux, macOS) systems.");
    // }

    Ok(())
}

/// Execute command, then if failed, adding error message
pub fn run_command(mut command: Command, error_message: &str) -> Result<()> {
    let status = command
        .status()
        .context(format!("Failed to execute command: {:?}", command))?;
    if !status.success() {
        anyhow::bail!("{}: Command exited with non-zero status.", error_message);
    }
    Ok(())
}

/// Install a file by writing a temporary copy next to `destination` and renaming it over.
///
/// A process that has the old file loaded (e.g. a running Neovim with `nvim_config.so`)
/// keeps reading the old inode, so it is not corrupted. The rename is atomic on the same
/// filesystem, so the destination is never left half written.
pub fn install_file(source: &std::path::Path, destination: &std::path::Path) -> Result<()> {
    let parent = destination
        .parent()
        .with_context(|| format!("No parent directory: {}", destination.display()))?;
    let name = destination
        .file_name()
        .with_context(|| format!("No file name: {}", destination.display()))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(".tmp-{}", std::process::id()));
    let temporary = parent.join(temporary_name);

    let result = (|| -> Result<()> {
        fs::copy(source, &temporary).with_context(|| {
            format!(
                "Failed to copy {} to {}",
                source.display(),
                temporary.display()
            )
        })?;
        fs::File::open(&temporary)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("Failed to sync {}", temporary.display()))?;
        fs::rename(&temporary, destination).with_context(|| {
            format!(
                "Failed to replace {} with {}",
                destination.display(),
                temporary.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = env::temp_dir().join(format!("dotfiles-utils-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_file_replaces_destination_without_touching_open_handles() {
        let dir = scratch_dir("install");
        let source = dir.join("new.so");
        let destination = dir.join("lib.so");
        fs::write(&source, b"new library").unwrap();
        fs::write(&destination, b"old library").unwrap();
        // A running process that already opened the old file.
        let mut loaded = fs::File::open(&destination).unwrap();

        install_file(&source, &destination).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"new library");
        let mut old = Vec::new();
        loaded.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old library");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_file_keeps_destination_when_source_is_missing() {
        let dir = scratch_dir("missing");
        let destination = dir.join("lib.so");
        fs::write(&destination, b"old library").unwrap();

        assert!(install_file(&dir.join("absent.so"), &destination).is_err());

        assert_eq!(fs::read(&destination).unwrap(), b"old library");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
