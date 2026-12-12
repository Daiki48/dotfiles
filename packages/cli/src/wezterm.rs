use anyhow::{Context, Result, bail};
use std::fs;
use std::process::{Command, Stdio};

use crate::common::Distro;
use crate::utils::{create_symlink, run_command};

const JETBRAINS_MONO_NERD_FONT: &str = "JetBrainsMono Nerd Font";
const NOTO_SANS_MONO_CJK_JP: &str = "Noto Sans Mono CJK JP";
const JETBRAINS_MONO_ARCHIVE_URL: &str =
    "https://github.com/ryanoasis/nerd-fonts/releases/latest/download/JetBrainsMono.tar.xz";
const WEZTERM_COPR_NIGHTLY: &str = "wezfurlong/wezterm-nightly";
const WEZTERM_APT_URI: &str = "https://apt.fury.io/wez/";
const WEZTERM_APT_GPG_KEY_URL: &str = "https://apt.fury.io/wez/gpg.key";
const WEZTERM_APT_KEYRING: &str = "/usr/share/keyrings/wezterm-fury.gpg";
const WEZTERM_APT_SOURCES: &str = "/etc/apt/sources.list.d/wezterm.sources";
const WEZTERM_APT_NIGHTLY_PACKAGE: &str = "wezterm-nightly";

/// Execute setup for Wezterm
pub fn setup(distro: &Distro) -> Result<()> {
    if !is_wezterm_installed() {
        println!("Wezterm is not found.");
        println!("Starting wezterm install...");
        wezterm_install(distro)?;
    } else {
        println!("Wezterm is already installed.");
    }

    wezterm_check()?;
    setup_fonts(distro)?;

    println!("\nSetting up symbolic link for Wezterm config...");
    create_symlink(".config/wezterm", ".config/wezterm")?;
    Ok(())
}

/// Checking Wezterm version
fn is_wezterm_installed() -> bool {
    Command::new("wezterm")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// WezTermのNightly版を導入する（Stableは長期間更新されないため）
fn wezterm_install(distro: &Distro) -> Result<()> {
    match distro {
        Distro::Ubuntu => {
            // 公式のAPTリポジトリ（Fury）を登録する
            let script = format!(
                "set -o pipefail; \
                 curl -fsSL '{WEZTERM_APT_GPG_KEY_URL}' \
                 | sudo gpg --yes --dearmor -o '{WEZTERM_APT_KEYRING}' \
                 && sudo chmod 644 '{WEZTERM_APT_KEYRING}' \
                 && printf '%s' \"$1\" | sudo tee '{WEZTERM_APT_SOURCES}' > /dev/null"
            );
            let mut repo_cmd = Command::new("bash");
            repo_cmd.args(["-c", &script, "bash", &wezterm_apt_sources()]);
            run_command(repo_cmd, "Failed to add the WezTerm APT repository.")?;

            let mut update_cmd = Command::new("sudo");
            update_cmd.arg("apt").arg("update");
            run_command(update_cmd, "Failed to run apt update.")?;

            let mut install_cmd = Command::new("sudo");
            install_cmd
                .arg("apt")
                .arg("install")
                .arg("-y")
                .arg(WEZTERM_APT_NIGHTLY_PACKAGE);
            run_command(install_cmd, "Failed to install wezterm-nightly.")?;
        }
        Distro::Fedora => {
            let mut copr_cmd = Command::new("sudo");
            copr_cmd
                .arg("dnf")
                .arg("copr")
                .arg("enable")
                .arg("-y")
                .arg(WEZTERM_COPR_NIGHTLY);
            run_command(copr_cmd, "Failed to enable the WezTerm nightly Copr.")?;

            let mut install_cmd = Command::new("sudo");
            install_cmd
                .arg("dnf")
                .arg("install")
                .arg("-y")
                .arg("wezterm");
            run_command(install_cmd, "Failed to install wezterm.")?;
        }
    }
    Ok(())
}

/// WezTermのAPTリポジトリ定義（deb822形式）
fn wezterm_apt_sources() -> String {
    format!(
        "Types: deb\n\
         URIs: {WEZTERM_APT_URI}\n\
         Suites: *\n\
         Components: *\n\
         Signed-By: {WEZTERM_APT_KEYRING}\n"
    )
}

fn wezterm_check() -> Result<()> {
    println!("\n------ Current Wezterm Version ------");
    match Command::new("wezterm").arg("--version").output() {
        Ok(output) => {
            if output.status.success() {
                print!("{}", String::from_utf8_lossy(&output.stdout));
            } else {
                eprintln!("Failed to get Wezterm version info. Stderr:");
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
            }
        }
        Err(e) => {
            eprintln!("Failed to execute 'wezterm --version': {}", e);
        }
    }
    println!("---------------------------------");
    Ok(())
}

/// WezTermの設定で使用するフォントを準備
fn setup_fonts(distro: &Distro) -> Result<()> {
    println!("\n------ Setting up WezTerm fonts ------");

    let mut installed = false;

    if is_font_face_available(JETBRAINS_MONO_NERD_FONT, "Medium") {
        println!("{JETBRAINS_MONO_NERD_FONT} is already installed.");
    } else {
        install_jetbrains_mono_nerd_font()?;
        installed = true;
    }

    if is_font_available(NOTO_SANS_MONO_CJK_JP) {
        println!("{NOTO_SANS_MONO_CJK_JP} is already installed.");
    } else {
        install_noto_sans_mono_cjk(distro)?;
        installed = true;
    }

    if installed {
        let mut cmd = Command::new("fc-cache");
        cmd.arg("-f");
        run_command(cmd, "Failed to refresh the font cache.")?;
    }

    if !is_font_face_available(JETBRAINS_MONO_NERD_FONT, "Medium") {
        bail!(
            "Font installation completed, but '{JETBRAINS_MONO_NERD_FONT} Medium' could not be found."
        );
    }
    if !is_font_available(NOTO_SANS_MONO_CJK_JP) {
        bail!("Font installation completed, but '{NOTO_SANS_MONO_CJK_JP}' could not be found.");
    }

    println!("---------------------------------------");
    Ok(())
}

/// fontconfigから指定したフォントファミリーを検索
fn is_font_available(family: &str) -> bool {
    let output = Command::new("fc-match")
        .args(["--format", "%{family}\n", family])
        .output();

    match output {
        Ok(output) if output.status.success() => {
            font_family_matches(&String::from_utf8_lossy(&output.stdout), family)
        }
        _ => false,
    }
}

fn font_family_matches(output: &str, family: &str) -> bool {
    output
        .lines()
        .flat_map(|line| line.split(','))
        .any(|candidate| candidate.trim() == family)
}

/// 指定したフォントファミリーとスタイルの組み合わせを検索
fn is_font_face_available(family: &str, style: &str) -> bool {
    let query = format!("{family}:style={style}");
    let output = Command::new("fc-match")
        .args(["--format", "%{family}\t%{style}\n", &query])
        .output();

    match output {
        Ok(output) if output.status.success() => {
            font_face_matches(&String::from_utf8_lossy(&output.stdout), family, style)
        }
        _ => false,
    }
}

fn font_face_matches(output: &str, family: &str, style: &str) -> bool {
    output.lines().any(|line| {
        let Some((families, styles)) = line.split_once('\t') else {
            return false;
        };
        font_family_matches(families, family)
            && styles.split(',').any(|candidate| candidate.trim() == style)
    })
}

/// Nerd Fonts公式リリースからJetBrains Monoをユーザー領域へ導入
fn install_jetbrains_mono_nerd_font() -> Result<()> {
    println!("Installing {JETBRAINS_MONO_NERD_FONT}...");

    let home_path = home::home_dir().context("Failed to get home directory")?;
    let font_dir = home_path
        .join(".local")
        .join("share")
        .join("fonts")
        .join("JetBrainsMonoNerdFont");
    fs::create_dir_all(&font_dir)
        .with_context(|| format!("Failed to create font directory: {}", font_dir.display()))?;

    // 一時ファイルを残さないよう、ダウンロード結果をtarへ直接渡す
    let script =
        format!("set -o pipefail; curl -fsSL '{JETBRAINS_MONO_ARCHIVE_URL}' | tar -xJ -C \"$1\"");
    let mut cmd = Command::new("bash");
    cmd.args(["-c", &script, "bash"]).arg(&font_dir);
    run_command(cmd, "Failed to install JetBrains Mono Nerd Font.")?;

    Ok(())
}

/// ディストリビューションの公式パッケージからNoto Sans Mono CJKを導入
fn install_noto_sans_mono_cjk(distro: &Distro) -> Result<()> {
    println!("Installing {NOTO_SANS_MONO_CJK_JP}...");

    let mut cmd = Command::new("sudo");
    match distro {
        Distro::Ubuntu => {
            cmd.arg("apt")
                .arg("install")
                .arg("-y")
                .arg("fonts-noto-cjk");
        }
        Distro::Fedora => {
            cmd.arg("dnf")
                .arg("install")
                .arg("-y")
                .arg("google-noto-sans-mono-cjk-vf-fonts");
        }
    }
    run_command(cmd, "Failed to install Noto Sans Mono CJK.")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{font_face_matches, font_family_matches, wezterm_apt_sources};

    #[test]
    fn aptリポジトリ定義は公式の鍵束を参照する() {
        assert_eq!(
            wezterm_apt_sources(),
            "Types: deb\nURIs: https://apt.fury.io/wez/\nSuites: *\nComponents: *\nSigned-By: /usr/share/keyrings/wezterm-fury.gpg\n"
        );
    }

    #[test]
    fn 複数名を持つフォントファミリーを検出できる() {
        assert!(font_family_matches(
            "JetBrainsMono Nerd Font,JetBrainsMono NF\n",
            "JetBrainsMono Nerd Font"
        ));
    }

    #[test]
    fn フォールバックした別フォントは検出しない() {
        assert!(!font_family_matches(
            "Noto Sans\n",
            "JetBrainsMono Nerd Font"
        ));
    }

    #[test]
    fn 指定したフォントウェイトを検出できる() {
        assert!(font_face_matches(
            "JetBrainsMono Nerd Font,JetBrainsMono NF\tMedium,Regular\n",
            "JetBrainsMono Nerd Font",
            "Medium"
        ));
    }

    #[test]
    fn 別のフォントウェイトは検出しない() {
        assert!(!font_face_matches(
            "JetBrainsMono Nerd Font,JetBrainsMono NF\tRegular\n",
            "JetBrainsMono Nerd Font",
            "Medium"
        ));
    }
}
