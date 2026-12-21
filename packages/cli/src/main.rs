mod alacritty;
mod antigravity;
mod claude;
mod clean_disk;
mod codex;
mod codex_tools;
mod common;
mod ghostty;
mod git_hooks;
mod mise;
mod neovim;
mod tmux;
mod utils;
mod wezterm;
mod zellij;
mod zsh;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::common::Distro;
use clap::{Parser, Subcommand};

/// Command line tool for dotfiles setup
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Specify the Linux distribution",
        default_value = "ubuntu"
    )]
    distro: Distro,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Pi の導入と隔離実行
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Pi(pi_tools::Action),
    /// Setup for Neovim (build and install from a specific tag)
    Neovim {
        /// Git tag to build (e.g. v0.12.0)
        #[arg(long)]
        tag: String,
    },
    /// Update Neovim to a specific tag version
    NeovimUpdate {
        /// Git tag to update to (e.g. v0.12.0)
        #[arg(long)]
        tag: String,
    },
    /// Build and deploy the nvim-config Rust library
    BuildNvimConfig,
    /// Setup for Zsh
    Zsh,
    /// Setup for Wezterm
    Wezterm,
    /// Setup for Alacritty
    Alacritty,
    /// Setup for Ghostty
    Ghostty,
    /// Setup for Zellij
    Zellij,
    /// Setup for tmux
    Tmux,
    /// Setup for mise and optionally install global tools
    Mise {
        /// Global tools to install (e.g. node@lts python@latest deno@latest)
        #[arg(value_name = "TOOL@VERSION")]
        tools: Vec<String>,
    },
    /// Setup for Claude Code
    Claude,
    /// Setup for Codex CLI
    Codex,
    /// Safely inspect and clean stale local development storage
    CleanDisk {
        /// Report candidates without deleting or prompting
        #[arg(long)]
        dry_run: bool,
        /// Use an explicit machine-local configuration file
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Refresh only managed Codex guardrail binaries from a task worktree
    #[command(hide = true)]
    CodexGuardrails,
    /// Link global rules for an installed Antigravity CLI (agy)
    Antigravity,
}

fn multicall_exit_code<I>(executable: &Path, args: I) -> Option<i32>
where
    I: IntoIterator<Item = OsString>,
{
    match executable.file_name().and_then(|name| name.to_str()) {
        Some("block-git-write") => {
            use codex_tools::agent_guard::{self, Agent};
            let args: Vec<_> = args.into_iter().collect();
            let first = args.first().and_then(|arg| arg.to_str());
            Some(match (first, args.len()) {
                (Some(flag @ ("--completion-stop" | "--claude-stop")), 1) => {
                    codex_tools::worktree::completion::hook_entrypoint(flag == "--claude-stop")
                }
                (None, 0) => agent_guard::hook_entrypoint(Agent::Codex),
                (Some("--claude"), 1) => agent_guard::hook_entrypoint(Agent::Claude),
                (Some("--agy"), 1) => agent_guard::hook_entrypoint(Agent::Antigravity),
                (Some("--claude-language"), 1) => codex_tools::reply_language::hook_entrypoint(),
                (Some("--git-hook"), _) => agent_guard::git_hook_entrypoint(args[1..].to_vec()),
                _ => 2,
            })
        }
        Some("codex-worktree") => Some(codex_tools::worktree::entrypoint(args)),
        Some("codex-delivery") => Some(codex_tools::delivery::entrypoint(args)),
        Some("codex-discussions") => Some(codex_tools::discussions::entrypoint(args)),
        Some("codex-gasostudy-control-plane") => Some(codex_tools::gasostudy::entrypoint(args)),
        Some("codex-task") => Some(codex_tools::task::entrypoint(args)),
        Some("codex-trash") => Some(codex_tools::trash::entrypoint(args)),
        Some("runner-storage-cleanup") => Some(codex_tools::runner_storage::entrypoint(args)),
        _ => None,
    }
}

fn run() -> anyhow::Result<()> {
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cli"));
    if let Some(code) = multicall_exit_code(&executable, std::env::args_os().skip(1)) {
        std::process::exit(code);
    }
    let cli = Cli::parse();

    match cli.command {
        #[cfg(target_os = "linux")]
        Commands::Pi(action) => pi_tools::run(action)?,
        Commands::Neovim { tag } => {
            println!(
                "🚀 Neovim ({}) のセットアップを開始します ({:?}) ...",
                tag, cli.distro
            );
            neovim::setup(&cli.distro, &tag)?;
            println!("\n✅ Neovimのセットアップが完了しました!");
        }
        Commands::NeovimUpdate { tag } => {
            println!(
                "🔄 Neovimをタグ {} にアップデートします ({:?}) ...",
                tag, cli.distro
            );
            neovim::update(&cli.distro, &tag)?;
            println!("\n✅ Neovimのアップデートが完了しました!");
        }
        Commands::BuildNvimConfig => {
            println!("🦀 Building nvim-config library...");
            let status = std::process::Command::new("cargo")
                .arg("build")
                .arg("-p")
                .arg("nvim-config")
                .arg("--release")
                .status()?;

            if !status.success() {
                anyhow::bail!("Failed to build nvim-config library");
            }
            println!("✅ Build successful!");
            println!("🚚 Copying library to Neovim config directory...");

            let lib_name = "nvim_config";
            let extension = if cfg!(target_os = "macos") {
                "dylib"
            } else {
                "so"
            };

            let source_path = PathBuf::from(format!("./target/release/lib{lib_name}.{extension}"));

            let dest_dir = home::home_dir()
                .ok_or_else(|| anyhow::anyhow!("Failed to get home directory"))?
                .join(".config/nvim/lua");

            std::fs::create_dir_all(&dest_dir)?;

            let dest_path = dest_dir.join(format!("{lib_name}.{extension}"));

            // 動いているNeovimが読み込んだライブラリを壊さないよう、上書きせずrenameで入れ替える。
            utils::install_file(&source_path, &dest_path)?;

            println!("✅ Library installed to {}", dest_path.display());
            println!("   Restart running Neovim instances to load the new library.");
        }
        Commands::Zsh => {
            println!("🚀 Starting Zsh setup for {:?} ...", cli.distro);
            zsh::setup(&cli.distro)?;
            println!("\n✅ Zsh setup completed successfully!");
        }
        Commands::Wezterm => {
            println!("🚀 Starting Wezterm setup for {:?} ...", cli.distro);
            wezterm::setup(&cli.distro)?;
            println!("\n✅ Wezterm setup completed successfully!");
        }
        Commands::Alacritty => {
            println!("🚀 Starting Alacritty setup for {:?} ...", cli.distro);
            alacritty::setup(&cli.distro)?;
            println!("\n✅ Alacritty setup completed successfully!");
        }
        Commands::Ghostty => {
            println!("🚀 Starting Ghostty setup for {:?} ...", cli.distro);
            ghostty::setup(&cli.distro)?;
            println!("\n✅ Ghostty setup completed successfully!");
        }
        Commands::Zellij => {
            println!("🚀 Starting Zellij setup for {:?} ...", cli.distro);
            zellij::setup(&cli.distro)?;
            println!("\n✅ Zellij setup completed successfully!");
        }
        Commands::Tmux => {
            println!("🚀 Starting tmux setup for {:?} ...", cli.distro);
            tmux::setup(&cli.distro)?;
            println!("\n✅ tmux setup completed successfully!");
        }
        Commands::Mise { tools } => {
            println!("🚀 Starting mise setup for {:?} ...", cli.distro);
            mise::setup(&cli.distro, &tools)?;
        }
        Commands::Claude => {
            claude::setup()?;
        }
        Commands::Codex => {
            codex::setup()?;
        }
        Commands::CleanDisk { dry_run, config } => {
            clean_disk::run(config.as_deref(), dry_run)?;
        }
        Commands::CodexGuardrails => {
            codex::refresh_guardrails()?;
        }
        Commands::Antigravity => {
            antigravity::setup()?;
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
