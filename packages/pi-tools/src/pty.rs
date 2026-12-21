use anyhow::{Context, Result, ensure};
use clap::Args;
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_KEYS: usize = 256;
const MAX_MARKER: usize = 1024;

#[derive(Debug, Args)]
pub struct Options {
    /// 制御端末へ送るキーを16進バイト列で指定する
    #[arg(long, value_name = "HEX")]
    keys_hex: Option<String>,
    /// 表示にこの文字列が現れてからキーを送る
    #[arg(long, requires = "keys_hex", value_name = "TEXT")]
    wait_for: Option<String>,
    /// キー送信までの短い待ち時間（wait-for 未指定時）
    #[arg(long, default_value_t = 300, value_name = "MS")]
    delay_ms: u64,
    /// 子プロセス全体の時間上限
    #[arg(long, default_value_t = 10, value_name = "SECONDS")]
    timeout: u64,
    /// 期待する子プロセスの終了コード
    #[arg(long, default_value_t = 0, value_name = "CODE")]
    exit_code: u8,
    /// 疑似端末内で実行するコマンド。標準入力は候補、標準出力は選択結果になる
    #[arg(last = true, required = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

struct Pty {
    master: File,
    slave: File,
}

fn open_pty() -> Result<Pty> {
    let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    ensure!(fd >= 0, "疑似端末を作成できません");
    let master = unsafe { File::from_raw_fd(fd) };
    ensure!(
        unsafe { libc::grantpt(master.as_raw_fd()) } == 0,
        "疑似端末を初期化できません"
    );
    ensure!(
        unsafe { libc::unlockpt(master.as_raw_fd()) } == 0,
        "疑似端末を初期化できません"
    );

    let mut name = [0 as libc::c_char; 256];
    ensure!(
        unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) } == 0,
        "疑似端末を開けません"
    );
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    ensure!(fd >= 0, "疑似端末を開けません");
    let slave = unsafe { File::from_raw_fd(fd) };
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    ensure!(
        unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ as _, &size) } == 0,
        "疑似端末の寸法を設定できません"
    );
    Ok(Pty { master, slave })
}

fn terminal_state(fd: i32) -> Result<libc::termios> {
    let mut state = std::mem::MaybeUninit::<libc::termios>::zeroed();
    ensure!(
        unsafe { libc::tcgetattr(fd, state.as_mut_ptr()) } == 0,
        "端末属性を読めません"
    );
    Ok(unsafe { state.assume_init() })
}

fn same_terminal_state(a: &libc::termios, b: &libc::termios) -> bool {
    a.c_iflag == b.c_iflag
        && a.c_oflag == b.c_oflag
        && a.c_cflag == b.c_cflag
        && a.c_lflag == b.c_lflag
        && a.c_line == b.c_line
        && a.c_cc == b.c_cc
        && unsafe { libc::cfgetispeed(a) == libc::cfgetispeed(b) }
        && unsafe { libc::cfgetospeed(a) == libc::cfgetospeed(b) }
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    ensure!(
        !text.is_empty() && text.len() <= MAX_KEYS * 2 && text.len().is_multiple_of(2),
        "キー列の長さが不正です"
    );
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            let high = digit(pair[0]).context("キー列は16進数で指定してください")?;
            let low = digit(pair[1]).context("キー列は16進数で指定してください")?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn read_candidates() -> Result<Vec<u8>> {
    let mut input = Vec::new();
    io::stdin()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut input)?;
    ensure!(input.len() <= MAX_INPUT, "候補の入力が大きすぎます");
    Ok(input)
}

fn read_output(mut stream: impl Read) -> Result<(Vec<u8>, bool)> {
    let mut output = Vec::new();
    let mut chunk = [0_u8; 8192];
    let mut exceeded = false;
    loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let room = MAX_OUTPUT.saturating_sub(output.len());
        output.extend_from_slice(&chunk[..count.min(room)]);
        exceeded |= count > room;
    }
    Ok((output, exceeded))
}

fn set_nonblocking(fd: i32) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(flags >= 0, "疑似端末を設定できません");
    ensure!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
        "疑似端末を設定できません"
    );
    Ok(())
}

fn pump_terminal(
    pty: &mut Pty,
    child: &mut std::process::Child,
    options: &Options,
    keys: Option<&[u8]>,
) -> Result<()> {
    let started = Instant::now();
    let timeout = Duration::from_secs(options.timeout);
    let delay = Duration::from_millis(options.delay_ms);
    let marker = options.wait_for.as_deref().map(str::as_bytes);
    let mut screen_tail = Vec::new();
    let mut sent = keys.is_none();
    let mut buffer = [0_u8; 4096];

    loop {
        ensure!(
            started.elapsed() < timeout,
            "疑似端末操作が時間上限に達しました"
        );
        if !sent
            && (marker.is_some_and(|m| screen_tail.windows(m.len()).any(|w| w == m))
                || (marker.is_none() && started.elapsed() >= delay))
        {
            let bytes = keys.context("キー入力がありません")?;
            pty.master
                .write_all(bytes)
                .context("疑似端末へキーを送れません")?;
            sent = true;
        }

        let mut pollfd = libc::pollfd {
            fd: pty.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = timeout.saturating_sub(started.elapsed());
        let wait = remaining.min(Duration::from_millis(50)).as_millis() as i32;
        let result = unsafe { libc::poll(&mut pollfd, 1, wait.max(1)) };
        ensure!(result >= 0, "疑似端末の表示を読めません");
        if pollfd.revents & libc::POLLIN != 0 {
            match pty.master.read(&mut buffer) {
                Ok(0) => {}
                Ok(count) => {
                    screen_tail.extend_from_slice(&buffer[..count]);
                    if screen_tail.len() > MAX_MARKER + buffer.len() {
                        screen_tail.drain(..screen_tail.len() - (MAX_MARKER + buffer.len()));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
                Err(_) => anyhow::bail!("疑似端末の表示を読めません"),
            }
        }
        // グループを停止するまで pid が再利用されないよう終了状態を残す。
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        ensure!(result == 0, "子プロセスを確認できません");
        if unsafe { info.si_pid() } != 0 {
            ensure!(sent, "キーを送る前に子プロセスが終了しました");
            break;
        }
    }
    Ok(())
}

pub(super) fn run(options: Options) -> Result<()> {
    let output = execute(options, read_candidates()?)?;
    io::stdout().lock().write_all(&output)?;
    Ok(())
}

fn execute(options: Options, candidates: Vec<u8>) -> Result<Vec<u8>> {
    ensure!(
        (1..=300).contains(&options.timeout) && options.delay_ms <= 10_000,
        "疑似端末の時間設定が不正です"
    );
    ensure!(
        options
            .wait_for
            .as_ref()
            .is_none_or(|s| !s.is_empty() && s.len() <= MAX_MARKER),
        "表示待ちの文字列が不正です"
    );
    let keys = options.keys_hex.as_deref().map(decode_hex).transpose()?;

    let mut pty = open_pty()?;
    set_nonblocking(pty.master.as_raw_fd())?;
    let before = terminal_state(pty.slave.as_raw_fd())?;

    let (program, args) = options
        .command
        .split_first()
        .context("コマンドがありません")?;
    let slave_fd = pty.slave.as_raw_fd();
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    command.stderr(Stdio::from(pty.slave.try_clone()?));
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("疑似端末の子プロセスを起動できません")?;
    let child_stdin = child.stdin.take().context("候補入力を接続できません")?;
    let writer = thread::spawn(move || {
        let mut input = child_stdin;
        input.write_all(&candidates)
    });
    let child_stdout = child.stdout.take().context("選択結果を接続できません")?;
    let reader = thread::spawn(move || read_output(child_stdout));

    let result = pump_terminal(&mut pty, &mut child, &options, keys.as_deref());
    // setsid で分離した子と、同じグループに残る孫を終了する。
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let status = child.wait()?;
    result?;
    ensure!(
        status.code() == Some(options.exit_code.into()),
        "疑似端末の子プロセスが想定外の終了コードでした"
    );
    // 別グループに移動した孫がパイプを保持しても無期限に join しない。
    let deadline = Instant::now() + Duration::from_secs(1);
    while !writer.is_finished() || !reader.is_finished() {
        ensure!(
            Instant::now() < deadline,
            "子プロセスの入出力が終了しません"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let writer_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("候補入力に失敗しました"))?;
    let output_result = reader
        .join()
        .map_err(|_| anyhow::anyhow!("選択結果を読めません"))?;
    writer_result.map_err(|_| anyhow::anyhow!("候補入力に失敗しました"))?;
    let (output, exceeded) = output_result?;
    ensure!(!exceeded, "選択結果が大きすぎます");

    let after = terminal_state(pty.slave.as_raw_fd())?;
    ensure!(
        same_terminal_state(&before, &after),
        "子プロセスが端末属性を復元しませんでした"
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_terminal_bytes_without_text_interpretation() {
        assert_eq!(decode_hex("1b5b420d").unwrap(), [0x1b, b'[', b'B', b'\r']);
        assert!(decode_hex("0g").is_err());
        assert!(decode_hex("0").is_err());
    }

    #[test]
    fn terminal_state_comparison_covers_control_flags_and_speed() {
        let mut a = unsafe { std::mem::zeroed::<libc::termios>() };
        let mut b = a;
        assert!(same_terminal_state(&a, &b));
        b.c_lflag = 1;
        assert!(!same_terminal_state(&a, &b));
        a.c_lflag = 1;
        b.c_cc[0] = 1;
        assert!(!same_terminal_state(&a, &b));
    }

    fn options(
        command: &[&str],
        keys: Option<&str>,
        wait_for: Option<&str>,
        exit_code: u8,
    ) -> Options {
        Options {
            keys_hex: keys.map(str::to_owned),
            wait_for: wait_for.map(str::to_owned),
            delay_ms: 10,
            timeout: 3,
            exit_code,
            command: command.iter().map(OsString::from).collect(),
        }
    }

    fn run_test_command(options: Options, candidates: &[u8]) -> Result<Vec<u8>> {
        execute(options, candidates.to_vec())
    }

    #[test]
    fn times_out_even_when_terminal_keeps_printing() {
        let mut opts = options(
            &["/bin/sh", "-c", "while :; do printf x >&2; done"],
            None,
            None,
            0,
        );
        opts.timeout = 1;
        assert!(
            execute(opts, vec![])
                .unwrap_err()
                .to_string()
                .contains("時間上限")
        );
    }

    #[test]
    fn rejects_unrestored_terminal() {
        let opts = options(&["/bin/sh", "-c", "stty -echo </dev/tty"], None, None, 0);
        assert!(
            execute(opts, vec![])
                .unwrap_err()
                .to_string()
                .contains("復元")
        );
    }

    #[test]
    fn sends_keys_after_display_and_returns_only_selected_stdout() {
        let command = [
            "/bin/sh",
            "-c",
            "IFS= read -r candidate; printf READY >&2; IFS= read -r key </dev/tty; printf 'choice:%s\\n' \"$candidate\"",
        ];
        let result = run_test_command(
            options(&command, Some("0d"), Some("READY"), 0),
            b"first\nsecond\n",
        )
        .expect("合成コマンドの成功");
        assert_eq!(result, b"choice:first\n");
    }

    #[test]
    fn accepts_a_nonzero_expected_exit_code() {
        let command = ["/bin/sh", "-c", "exit 7"];
        let result = run_test_command(options(&command, None, None, 7), b"")
            .expect("指定の終了コードを受け付ける");
        assert!(result.is_empty());
    }
}
