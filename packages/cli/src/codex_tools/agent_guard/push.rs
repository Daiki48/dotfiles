//! pushの送り元をGitで解決し、tagの許可は実際のpush先のmainから取得する。
use super::{Denial, Path, plain_name, protected_branch, run_git};
use crate::codex_tools::guard::github_repository_from_url;

pub(super) const DECLARATION: &str = ".github/agent-pushable-tags";
const UNKNOWN: &str = "push先またはrefを特定できません。remoteと単一のrefを明示してください";

fn repository(cwd: Option<&Path>, remote: &str) -> Result<String, Denial> {
    let url = run_git(cwd, &["remote", "get-url", "--push", "--all", remote]).ok_or(UNKNOWN)?;
    github_repository_from_url(&url)
        .filter(|repo| repo.split('/').all(plain_name))
        .ok_or_else(|| UNKNOWN.into())
}

fn ensure_new(
    repo: &str,
    name: &str,
    read: &impl Fn(&str) -> Option<String>,
) -> Result<(), Denial> {
    if !name.split('/').all(plain_name) {
        return Err(UNKNOWN.into());
    }
    let prefix = format!("refs/tags/{name}");
    let refs = read(&format!("repos/{repo}/git/matching-refs/tags/{name}")).ok_or(UNKNOWN)?;
    let refs: Vec<serde_json::Value> = serde_json::from_str(&refs).map_err(|_| UNKNOWN)?;
    for entry in refs {
        let reference = entry["ref"].as_str().ok_or(UNKNOWN)?;
        if !reference.starts_with(&prefix) || reference == prefix {
            return Err("既存のtagへのpushはできません".into());
        }
    }
    Ok(())
}

fn declared(contents: &str, name: &str) -> Result<bool, Denial> {
    let patterns = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| format!(r"\A(?:{line})\z"));
    let set = regex::RegexSet::new(patterns).map_err(|_| "tagの宣言が不正です")?;
    Ok(set.is_match(name))
}

/// trueなら操作ごとの確認が必要。送り元と送り先で名前を変えるtag pushは認めない。
pub(super) fn review(
    rest: &[String],
    cwd: Option<&Path>,
    read: impl Fn(&str) -> Option<String>,
) -> Result<bool, Denial> {
    let mut positional = Vec::new();
    let mut options = true;
    let mut lease = false;
    for token in rest {
        match token.as_str() {
            "--" if options => options = false,
            "--force-with-lease" if options => lease = true,
            opt if options && opt.starts_with("--force-with-lease=") => lease = true,
            "-u"
            | "--set-upstream"
            | "-n"
            | "--dry-run"
            | "-v"
            | "--verbose"
            | "-q"
            | "--quiet"
            | "--porcelain"
            | "--progress"
            | "--atomic"
            | "--no-follow-tags"
            | "--force-if-includes"
                if options =>
            {
                continue;
            }
            opt if opt.starts_with('-') || opt.starts_with('+') => {
                return Err("一括・強制・削除や判定できないpushオプションは使用できません".into());
            }
            value => positional.push(value),
        }
    }
    let [remote, spec] = positional.as_slice() else {
        return Err(UNKNOWN.into());
    };
    if !plain_name(remote)
        || !spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._/:".contains(c))
    {
        return Err(UNKNOWN.into());
    }
    for key in ["push.followTags", &format!("remote.{remote}.mirror")] {
        if run_git(
            cwd,
            &["config", "--type=bool", "--default=false", "--get", key],
        )
        .as_deref()
            != Some("false")
        {
            return Err("暗黙のtag送信やmirrorを無効にしてください".into());
        }
    }
    // remote.<name>.push は送り先を省略した短いrefspecも書き換え得る。
    if run_git(
        cwd,
        &["config", "--get-all", &format!("remote.{remote}.push")],
    )
    .is_some()
    {
        return Err(UNKNOWN.into());
    }
    let (src, dst) = spec
        .split_once(':')
        .map_or((*spec, None), |(s, d)| (s, Some(d)));
    let source = run_git(
        cwd,
        &[
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "--end-of-options",
            src,
        ],
    )
    .ok_or(UNKNOWN)?;
    if let Some(tag) = source.strip_prefix("refs/tags/") {
        if lease || (src != tag && src != source) || dst.is_some_and(|d| d != source) {
            return Err(UNKNOWN.into());
        }
        let repo = repository(cwd, remote)?;
        ensure_new(&repo, tag, &read)?;
        let contents = read(&format!("repos/{repo}/contents/{DECLARATION}?ref=main"))
            .ok_or("tagの宣言を取得できません")?;
        return Ok(!declared(&contents, tag)?);
    }
    let branch = source.strip_prefix("refs/heads/").ok_or(UNKNOWN)?;
    if src != "HEAD" && src != branch && src != source {
        return Err(UNKNOWN.into());
    }
    let destination = match dst {
        None => branch,
        Some(d) if d == "HEAD" || d.starts_with("tags/") || d.starts_with("heads/") => {
            return Err(UNKNOWN.into());
        }
        Some(d) if d.starts_with("refs/") => d.strip_prefix("refs/heads/").ok_or(UNKNOWN)?,
        Some(d) => {
            // 短い送り先はremoteの既存tagにも解決される。
            ensure_new(&repository(cwd, remote)?, d, &read)?;
            d
        }
    };
    if protected_branch(cwd, remote, destination) {
        return Err(format!(
            "保護branch（{destination}）へ直接pushせず、作業branchからPRを経由してください"
        ));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn push_uses_local_refs_and_only_the_push_repository_main() {
        let dir = std::env::temp_dir().join(format!("guard-tags-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "feat/x"]);
        let tree = git(&["mktree"]);
        let oid = git(&[
            "-c",
            "user.name=Example",
            "-c",
            "user.email=test@example.org",
            "commit-tree",
            &tree,
            "-m",
            "fixture",
        ]);
        git(&["update-ref", "HEAD", &oid]);
        for tag in ["v1.2.3-staging.1", "v1.2.3", "v1.2.3-staging.0"] {
            git(&["update-ref", &format!("refs/tags/{tag}"), &oid]);
        }
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/fetch.git",
        ]);
        git(&[
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:example/publish.git",
        ]);
        let check = |args: &str, declaration: Option<&str>, refs: Option<&str>| {
            let rest = args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            review(&rest, Some(&dir), |path| {
                if path.starts_with("repos/example/publish/git/matching-refs/tags/") {
                    refs.map(String::from)
                } else {
                    assert_eq!(
                        path,
                        "repos/example/publish/contents/.github/agent-pushable-tags?ref=main"
                    );
                    declaration.map(String::from)
                }
            })
        };
        let rules = Some(r"^v[0-9]+\.[0-9]+\.[0-9]+-staging\.[1-9][0-9]*$");
        let absent = Some("[]");
        for args in [
            "origin v1.2.3-staging.1",
            "origin refs/tags/v1.2.3-staging.1",
        ] {
            assert_eq!(check(args, rules, absent), Ok(false));
            assert!(check(args, None, absent).is_err());
            assert!(check(args, Some(".*\n["), absent).is_err());
            assert!(check(args, rules, None).is_err());
            assert!(
                check(
                    args,
                    rules,
                    Some(r#"[{"ref":"refs/tags/v1.2.3-staging.1"}]"#)
                )
                .is_err()
            );
        }
        for args in ["origin v1.2.3", "origin v1.2.3-staging.0"] {
            assert_eq!(check(args, rules, absent), Ok(true));
        }
        for args in [
            "origin feat/x",
            "-u origin feat/x",
            "--force-with-lease origin feat/x",
        ] {
            assert_eq!(check(args, None, None), Ok(false));
        }
        let existing = Some(r#"[{"ref":"refs/tags/v1.2.3"}]"#);
        assert!(check("origin HEAD:v1.2.3", rules, existing).is_err());
        for args in [
            "origin HEAD:refs/tags/v1.2.3",
            "origin HEAD:tags/v1.2.3",
            "origin v1.2.3:refs/heads/other",
            "origin missing",
            "origin +v1.2.3-staging.1",
            "--force origin v1.2.3-staging.1",
            "--force-with-lease origin v1.2.3-staging.1",
            "--delete origin v1.2.3-staging.1",
            "origin :v1.2.3-staging.1",
            "origin feat/x v1.2.3-staging.1",
            "--tags origin",
            "--mirror origin",
            "--follow-tags origin feat/x",
            "origin HEAD:refs/heads/main",
        ] {
            assert!(check(args, rules, absent).is_err(), "{args}");
        }
        git(&[
            "remote",
            "set-url",
            "--add",
            "--push",
            "origin",
            "https://github.com/example/other",
        ]);
        assert!(check("origin v1.2.3-staging.1", rules, absent).is_err());
        git(&["config", "push.followTags", "true"]);
        assert!(check("origin feat/x", rules, absent).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
