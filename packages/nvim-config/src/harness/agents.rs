//! ハーネスのAgents欄を組み立てる純粋なロジック。Neovim APIに依存しないためunit testで検証する。

/// ハーネスから起動できるエージェントの定義。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agent {
    /// 一覧に表示する名前。
    pub name: &'static str,
    /// `:terminal`へ渡すコマンド。
    pub command: &'static str,
}

/// 一覧の表示順。`:Codex`や`:terminal claude`で手動起動したものも同じコマンド名で検出する。
pub const AGENTS: [Agent; 3] = [
    Agent {
        name: "claude",
        command: "claude",
    },
    Agent {
        name: "codex",
        command: "codex",
    },
    Agent {
        name: "agy",
        command: "agy",
    },
];

/// ターミナルbufferの実行状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Running,
    Exited,
}

/// 開いているエージェントのターミナルbuffer。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub agent: usize,
    pub buf: i32,
    pub state: SessionState,
}

/// 一覧の各行に対応する操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction {
    /// 既存セッションのbufferへ移動する。
    Open { agent: usize, buf: i32 },
    /// 未起動のエージェントを新しく起動する。
    Start { agent: usize },
}

impl LineAction {
    pub fn agent(self) -> usize {
        match self {
            LineAction::Open { agent, .. } | LineAction::Start { agent } => agent,
        }
    }
}

/// `term://{cwd}//{pid}:{cmd}`形式のbuffer名から実行コマンドを取り出す。
pub fn terminal_command(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("term://")?;
    let mut search_from = 0;
    while let Some(offset) = rest[search_from..].find("//") {
        let after = &rest[search_from + offset + 2..];
        let digits = after.chars().take_while(char::is_ascii_digit).count();
        if digits > 0
            && let Some(command) = after[digits..].strip_prefix(':')
        {
            return Some(command);
        }
        search_from += offset + 2;
    }
    None
}

/// 実行コマンドの先頭語からエージェントを特定する。pathや`.exe`は無視する。
pub fn agent_index(command: &str) -> Option<usize> {
    let program = command.split_whitespace().next()?;
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    AGENTS.iter().position(|agent| agent.command == base)
}

/// ハーネスbufferの表示行と、行ごとの操作を返す。
pub fn render(cwd: &str, sessions: &[Session]) -> (Vec<String>, Vec<Option<LineAction>>) {
    let mut lines = vec![
        format!("Harness  {cwd}"),
        String::new(),
        "Agents".to_string(),
    ];
    let mut actions = vec![None, None, None];

    for (index, agent) in AGENTS.iter().enumerate() {
        let mut own: Vec<&Session> = sessions.iter().filter(|s| s.agent == index).collect();
        own.sort_by_key(|s| s.buf);
        if own.is_empty() {
            lines.push(format!("  {:<8} -  未起動", agent.name));
            actions.push(Some(LineAction::Start { agent: index }));
            continue;
        }
        for session in own {
            let state = match session.state {
                SessionState::Running => "●  実行中",
                SessionState::Exited => "○  終了",
            };
            lines.push(format!(
                "  {:<8} {state}  (buf {})",
                agent.name, session.buf
            ));
            actions.push(Some(LineAction::Open {
                agent: index,
                buf: session.buf,
            }));
        }
    }

    lines.push(String::new());
    lines.push("<CR> 開く/起動  n 新規セッション  r 更新  q 閉じる".to_string());
    actions.extend([None, None]);
    (lines, actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_command_extracts_command_after_pid() {
        assert_eq!(
            terminal_command("term://~/work/project//12345:claude"),
            Some("claude")
        );
        assert_eq!(
            terminal_command("term:///tmp/a//b//42:codex --model x"),
            Some("codex --model x")
        );
        assert_eq!(terminal_command("/tmp/file.rs"), None);
        assert_eq!(terminal_command("term://~/no-pid"), None);
    }

    #[test]
    fn agent_index_matches_program_name_only() {
        assert_eq!(agent_index("claude"), Some(0));
        assert_eq!(agent_index("/usr/local/bin/codex --full-auto"), Some(1));
        assert_eq!(agent_index(r"C:\tools\agy.exe"), Some(2));
        assert_eq!(agent_index("zsh"), None);
        assert_eq!(agent_index("claudette"), None);
    }

    #[test]
    fn render_lists_sessions_and_unstarted_agents_with_actions() {
        let sessions = [
            Session {
                agent: 0,
                buf: 12,
                state: SessionState::Exited,
            },
            Session {
                agent: 0,
                buf: 7,
                state: SessionState::Running,
            },
        ];
        let (lines, actions) = render("~/dotfiles", &sessions);

        assert_eq!(lines.len(), actions.len());
        assert_eq!(lines[0], "Harness  ~/dotfiles");
        assert_eq!(lines[3], "  claude   ●  実行中  (buf 7)");
        assert_eq!(lines[4], "  claude   ○  終了  (buf 12)");
        assert_eq!(lines[5], "  codex    -  未起動");
        assert_eq!(actions[3], Some(LineAction::Open { agent: 0, buf: 7 }));
        assert_eq!(actions[5], Some(LineAction::Start { agent: 1 }));
        assert_eq!(actions[6], Some(LineAction::Start { agent: 2 }));
        assert_eq!(actions[0], None);
    }
}
