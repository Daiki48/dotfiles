// 対話専用。隔離側には選択中のモデルだけを見せ、起動引数と選択権はホストに残す。
use super::*;
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    net::{TcpListener, TcpStream},
    os::unix::process::CommandExt,
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    entries: Vec<Entry>,
    lock: Option<PathBuf>,
    check: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    program: PathBuf,
    service: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    profile: Profile,
}

impl Catalog {
    pub(super) fn load(root: &Path) -> Result<Option<Self>> {
        let path = root.join("servers.json");
        if let Err(e) = fs::symlink_metadata(&path) {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(e.into());
        }
        private(&path, false)?;
        let list: Self = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("起動設定を確認してください"))?;
        ensure!(
            (1..=16).contains(&list.entries.len()),
            "候補数を確認してください"
        );
        if list.entries.iter().any(|e| e.service.is_none()) {
            ensure!(
                list.lock.as_deref().is_some_and(Path::is_absolute)
                    && list.check.as_deref().is_some_and(Path::is_absolute),
                "自動起動には共通ロックと空き検査が必要です"
            );
        }
        let first = &list.entries[0].profile;
        for (i, e) in list.entries.iter().enumerate() {
            e.profile.validate()?;
            ensure!(
                e.program.is_absolute()
                    && !e.name.trim().is_empty()
                    && e.name.len() <= 96
                    && !e.name.contains(char::is_control)
                    && !list.entries[..i].iter().any(|v| v.name == e.name)
                    && e.profile.vault_item.is_none()
                    && e.profile.seconds == first.seconds
                    && e.profile.requests == first.requests,
                "起動設定が不正です"
            );
        }
        Ok(Some(list))
    }

    fn choose(&self, current: usize) -> Result<usize> {
        eprintln!("モデルを選択（番号と Enter、空 Enter で戻る）");
        for (i, e) in self.entries.iter().enumerate() {
            eprintln!(
                "{} {} {}（{} / {}）",
                i + 1,
                if i == current { "*" } else { " " },
                e.name,
                e.profile.context,
                e.profile.thinking
            );
        }
        let mut input = String::new();
        ensure!(
            std::io::stdin().read_line(&mut input)? > 0,
            "選択が中断されました"
        );
        Ok(input
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|&i| i < self.entries.len())
            .unwrap_or(current))
    }

    pub(super) fn interact(
        &self,
        dialog: &mut dialog::Dialog,
        dir: &Path,
        binary: &Path,
        options: &Options,
    ) -> Result<()> {
        let root = dir.parent().unwrap();
        let _guard = memory::lock(root)?;
        let _shared = if let Some(path) = &self.lock {
            ensure!(path.is_absolute(), "ロックには絶対パスが必要です");
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            ensure!(
                file.metadata()?.is_file()
                    && file.metadata()?.uid() == fs::metadata("/proc/self")?.uid(),
                "ロックを確認してください"
            );
            file.try_lock().context("推論資源は使用中です")?;
            Some(file)
        } else {
            None
        };
        let last = root.join("last-model");
        let save = options.dialog || options.new_dialog;
        let mut current = 0;
        if save && last.try_exists()? {
            private(&last, false)?;
            let name = fs::read_to_string(&last)?;
            current = self
                .entries
                .iter()
                .position(|e| e.name == name)
                .unwrap_or(0);
        }
        let budget = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(
            self.entries[0].profile.requests,
        ));
        supervise::timeout(self.entries[0].profile.seconds, None);
        loop {
            let entry = &self.entries[current];
            let p = &entry.profile;
            eprintln!("{} を準備中（{} / {}）", entry.name, p.context, p.thinking);
            let mut server = if entry.service.is_some() {
                let (pid, models) = entry.router()?;
                ensure!(
                    models.iter().any(|m| m["id"] == p.model
                        && m["context_length"]
                            .as_u64()
                            .is_some_and(|n| n >= u64::from(p.context))),
                    "ルーターのモデルまたは枠を確認してください"
                );
                Server { child: None, pid }
            } else {
                for other in self.entries.iter().filter(|v| v.service.is_some()) {
                    let (_, models) = other.router()?;
                    ensure!(
                        idle(&models),
                        "ルーターが使用中です。解放後に再開してください"
                    );
                }
                Server::start(entry, self.check.as_deref())?
            };
            if save {
                let tmp = root.join(format!("selection-{}", unique()));
                write_new(&tmp, entry.name.as_bytes(), 0o600)?;
                fs::rename(tmp, &last)?;
            }
            // Unix ソケット名に使える長さを確保する。
            let runtime = tempfile::Builder::new()
                .prefix("run-")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .tempdir_in(dir)?
                .keep();
            sandbox::config(&runtime, p)?;
            write_new(
                &runtime.join("resume.ts"),
                include_bytes!("resume.ts"),
                0o600,
            )?;
            let route = gateway::managed(&runtime, p, server.pid, budget.clone())?;
            loop {
                match dialog.launch(&runtime, binary, p, options, Some(&mut server))? {
                    dialog::Next::Quit => return Ok(()),
                    dialog::Next::Resume if save => dialog.choose()?,
                    dialog::Next::Resume => anyhow::bail!("無保存では再開できません"),
                    dialog::Next::Model => {
                        let next = self.choose(current)?;
                        if next != current {
                            current = next;
                            break;
                        }
                    }
                }
            }
            drop(route);
            drop(server);
        }
    }
}

fn command(program: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(program.parent().unwrap_or(Path::new("/")))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let parent = std::process::id();
    // タイムアウト、端末切断、強制終了でも子だけを停止する。
    unsafe {
        c.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
                || libc::getppid() as u32 != parent
            {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
    }
    c
}

fn idle(models: &[Value]) -> bool {
    !models.is_empty() && models.iter().all(|m| m["status"]["value"] == "unloaded")
}

impl Entry {
    fn router(&self) -> Result<(u32, Vec<Value>)> {
        let service = self.service.as_ref().context("サービス名が必要です")?;
        ensure!(
            service.ends_with(".service") && !service.starts_with('-') && self.args.is_empty(),
            "サービス設定を確認してください"
        );
        let result = Command::new("/usr/bin/systemctl")
            .current_dir("/")
            .args(["--user", "show", "-p", "MainPID", "--value", "--", service])
            .output()?;
        ensure!(result.status.success(), "サービスを確認できません");
        let pid: u32 = std::str::from_utf8(&result.stdout)?.trim().parse()?;
        ensure!(
            pid > 0 && fs::read_link(format!("/proc/{pid}/exe"))? == self.program.canonicalize()?,
            "ルーターの実行ファイルが一致しません"
        );
        let mut data = probe(&self.profile, pid, "/v1/models")?;
        Ok((pid, serde_json::from_value(data["data"].take())?))
    }
}

pub(super) struct Server {
    child: Option<Child>,
    pid: u32,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Server {
    pub(super) fn alive(&mut self) -> Result<()> {
        if let Some(child) = &mut self.child {
            ensure!(
                child.try_wait()?.is_none(),
                "推論サーバーが終了しました。空きと設定を確認し再開してください"
            );
        }
        Ok(())
    }

    fn start(e: &Entry, check: Option<&Path>) -> Result<Self> {
        let p = &e.profile;
        TcpListener::bind(("127.0.0.1", p.port)).context("推論ポートは使用中です")?;
        if let Some(check) = check {
            ensure!(
                check.is_absolute() && command(check).status()?.success(),
                "推論資源の空きを確認してください"
            );
        }
        let child = command(&e.program)
            .args(&e.args)
            .spawn()
            .context("起動に失敗しました")?;
        let mut server = Self {
            pid: child.id(),
            child: Some(child),
        };
        let start = Instant::now();
        loop {
            server.alive()?;
            ensure!(
                start.elapsed() < Duration::from_secs(120),
                "推論の準備が時間切れです"
            );
            if let Ok(models) = probe(p, server.pid, "/v1/models")
                && let Ok(props) = probe(p, server.pid, "/props")
            {
                ensure!(
                    models["data"][0]["id"] == p.model
                        && props["default_generation_settings"]["n_ctx"] == p.context,
                    "モデルまたは実行枠が一致しません"
                );
                return Ok(server);
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

// 接続後、サーバー側の確立済みソケットが起動した PID に属することを送信前に確認。
fn connect(port: u16, pid: u32, seconds: u32) -> Result<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port))?;
    let local = format!("0100007F:{port:04X}");
    let peer = format!("0100007F:{:04X}", stream.local_addr()?.port());
    for _ in 0..40 {
        let table = fs::read_to_string("/proc/net/tcp")?;
        if let Some(inode) = table.lines().find_map(|line| {
            let mut parts = line.split_whitespace().skip(1);
            if parts.next()? == local && parts.next()? == peer && parts.next()? == "01" {
                parts.nth(5)
            } else {
                None
            }
        }) && inode != "0"
        {
            let socket = PathBuf::from(format!("socket:[{inode}]"));
            ensure!(
                fs::read_dir(format!("/proc/{pid}/fd"))?
                    .flatten()
                    .any(|f| fs::read_link(f.path()).ok().as_ref() == Some(&socket)),
                "推論先の所有者が違います"
            );
            let timeout = Some(Duration::from_secs(seconds.into()));
            stream.set_read_timeout(timeout)?;
            stream.set_write_timeout(timeout)?;
            return Ok(stream);
        }
        thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("推論先を確認できません")
}

pub(super) fn request(
    p: &Profile,
    pid: u32,
    path: &str,
    body: Option<&[u8]>,
) -> Result<Box<dyn Read + Send + Sync>> {
    let mut stream = connect(p.port, pid, if body.is_some() { p.seconds } else { 2 })?;
    let method = if body.is_some() { "POST" } else { "GET" };
    let bytes = body.unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        p.port,
        bytes.len()
    )?;
    stream.write_all(bytes)?;
    let mut reader = BufReader::new(stream);
    let mut chunked = false;
    let mut length = None;
    for i in 0..64 {
        let mut line = String::new();
        (&mut reader).take(8192).read_line(&mut line)?;
        ensure!(line.ends_with("\r\n"), "推論応答が不正です");
        if i == 0 {
            ensure!(
                line.starts_with("HTTP/1.1 200 ") || line.starts_with("HTTP/1.0 200 "),
                "推論の準備ができていません"
            );
        } else if line == "\r\n" {
            if chunked {
                return Ok(Box::new(chunked_transfer::Decoder::new(reader)));
            }
            return Ok(Box::new(reader.take(length.unwrap_or(u64::MAX))));
        } else if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("transfer-encoding") {
                ensure!(
                    value.trim().eq_ignore_ascii_case("chunked"),
                    "未対応の転送形式です"
                );
                chunked = true;
            } else if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse()?);
            }
        }
    }
    anyhow::bail!("推論応答が大きすぎます")
}

fn probe(p: &Profile, pid: u32, path: &str) -> Result<Value> {
    Ok(serde_json::from_reader(
        request(p, pid, path, None)?.take(1024 * 1024),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(port: u16) -> Entry {
        serde_json::from_value(json!({"name":"Example","program":"/usr/bin/false","profile":{
            "model":"fixture","port":port,"context":8192,"output":1024,"reserve":2048,"recent":2048,"thinking":"off","requests":4,"seconds":5
        }})).unwrap()
    }

    #[test]
    fn launch_requires_both_capacity_check_and_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("servers.json");
        let mut config = json!({"entries":[{"name":"Example","program":"/example/server","profile":{
            "model":"fixture","port":23456,"context":8192,"output":1024,"reserve":2048,"recent":2048,"thinking":"off","requests":4,"seconds":5
        }}]});
        write_new(&path, &serde_json::to_vec(&config)?, 0o600)?;
        for (lock, check, allowed) in [
            (None, None, false),
            (Some("/example/lock"), None, false),
            (None, Some("/example/check"), false),
            (Some("/example/lock"), Some("/example/check"), true),
        ] {
            config["lock"] = json!(lock);
            config["check"] = json!(check);
            fs::write(&path, serde_json::to_vec(&config)?)?;
            assert_eq!(Catalog::load(dir.path()).is_ok(), allowed);
        }
        Ok(())
    }

    #[test]
    fn busy_unknown_or_loading_router_is_not_idle() {
        assert!(idle(&[json!({"status":{"value":"unloaded"}})]));
        assert!(!idle(&[]));
        assert!(!idle(&[json!({})]));
        assert!(!idle(&[
            json!({"status":{"value":"unloaded"}}),
            json!({"status":{"value":"loading"}})
        ]));
    }

    #[test]
    fn rejects_occupied_port_and_failed_preflight() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let e = fixture(listener.local_addr()?.port());
        assert!(
            Server::start(&e, None)
                .err()
                .unwrap()
                .to_string()
                .contains("ポート")
        );
        assert!(TcpStream::connect(listener.local_addr()?).is_ok());
        drop(listener);
        let e = fixture(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port());
        assert!(
            Server::start(&e, Some(Path::new("/usr/bin/false")))
                .err()
                .unwrap()
                .to_string()
                .contains("空き")
        );
        assert!(
            Server::start(&e, None)
                .err()
                .unwrap()
                .to_string()
                .contains("終了")
        );
        Ok(())
    }

    #[test]
    fn wrong_owner_receives_no_payload() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let entry = fixture(listener.local_addr()?.port());
        let receiver = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 1];
            stream.read(&mut buf).unwrap()
        });
        assert!(request(&entry.profile, 0, "/v1/chat/completions", Some(b"fixture")).is_err());
        assert_eq!(receiver.join().unwrap(), 0);
        Ok(())
    }

    #[test]
    fn verifies_model_slot_and_decodes_stream_then_releases_port() -> Result<()> {
        let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        let mut entry = fixture(port);
        entry.program = "/usr/bin/python3".into();
        entry.args=vec!["-c".into(),r#"
import http.server,sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"fixture"}],"default_generation_settings":{"n_ctx":8192}}')
    def do_POST(self):
        self.rfile.read(int(self.headers['Content-Length']))
        self.send_response(200)
        self.send_header('Transfer-Encoding','chunked')
        self.end_headers()
        self.wfile.write(b'4\r\ntest\r\n0\r\n\r\n')
http.server.HTTPServer(('127.0.0.1',int(sys.argv[1])),Handler).serve_forever()
"#.into(),port.to_string()];
        entry.profile.context = 16384;
        assert!(
            Server::start(&entry, None)
                .err()
                .unwrap()
                .to_string()
                .contains("実行枠")
        );
        entry.profile.context = 8192;
        let server = Server::start(&entry, None)?;
        let mut body = String::new();
        request(
            &entry.profile,
            server.pid,
            "/v1/chat/completions",
            Some(b"{}"),
        )?
        .read_to_string(&mut body)?;
        assert_eq!(body, "test");
        drop(server);
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        Ok(())
    }
}
