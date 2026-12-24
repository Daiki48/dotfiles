use super::*;
use serde_json::Value;
use std::{
    io::Read,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tiny_http::{Header, Method, Request, Response, Server};

// 保管庫を使うのはホスト側だけ。子の標準出力やエラーを診断に含めない。
fn password(bw: &Path, id: &str, input: Stdio) -> Result<String> {
    ensure!(
        id.len() == 36
            && id
                .bytes()
                .enumerate()
                .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }),
        "項目 ID が不正です"
    );
    let command = || {
        let mut c = Command::new(bw);
        c.env_clear()
            .env("HOME", env::var_os("HOME").unwrap_or_default())
            .env("PATH", "/usr/local/bin:/usr/bin")
            .stderr(Stdio::null());
        c
    };
    eprintln!("ホストで Bitwarden の解除が必要です。端末で入力してください");
    let unlock = command().args(["unlock", "--raw"]).stdin(input).output()?;
    ensure!(unlock.status.success(), "解除できません");
    let session = std::str::from_utf8(&unlock.stdout)?.trim();
    ensure!(
        !session.is_empty() && session.bytes().all(|b| b.is_ascii_graphic()),
        "解除できません"
    );
    let item = command()
        .env("BW_SESSION", session)
        .args(["get", "item", id, "--raw"])
        .output()?;
    ensure!(item.status.success(), "項目を取得できません");
    extract(&item.stdout, id)
}

fn extract(bytes: &[u8], id: &str) -> Result<String> {
    let item: Value =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("項目を検証できません"))?;
    ensure!(
        item["id"] == id && item["deletedDate"].is_null(),
        "項目が一致しません"
    );
    let key = item["login"]["password"]
        .as_str()
        .context("認証情報がありません")?;
    ensure!(
        !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
        "認証情報が不正です"
    );
    Ok(key.to_owned())
}

fn payload(req: &mut Request, p: &Profile) -> Result<Vec<u8>> {
    ensure!(
        req.method() == &Method::Post && req.url() == "/v1/chat/completions",
        "許可されていない操作"
    );
    let mut data = Vec::new();
    req.as_reader().take(4_194_305).read_to_end(&mut data)?;
    ensure!(data.len() <= 4_194_304, "入力上限");
    let mut body: Value = serde_json::from_slice(&data)?;
    ensure!(
        body["model"] == p.model && body["stream"] == true,
        "許可されていないモデル"
    );
    let mut filtered = serde_json::Map::new();
    for name in [
        "model",
        "messages",
        "tools",
        "tool_choice",
        "temperature",
        "top_p",
        "stream",
        "stream_options",
        "parallel_tool_calls",
    ] {
        if let Some(value) = body.get_mut(name) {
            filtered.insert(name.to_string(), value.take());
        }
    }
    // モデル側からの外部参照やファイル入力は通さない。
    let messages = filtered
        .get("messages")
        .and_then(Value::as_array)
        .context("入力なし")?;
    for m in messages {
        let content = &m["content"];
        ensure!(
            content.is_string()
                || content.is_null()
                || content.as_array().is_some_and(|a| a
                    .iter()
                    .all(|v| v["type"] == "text" && v["text"].is_string())),
            "テキスト入力専用"
        );
    }
    filtered.insert("max_tokens".into(), p.output.into());
    filtered.insert("chat_template_kwargs".into(),serde_json::json!({"enable_thinking":p.thinking!="off","reasoning_effort":if p.thinking=="off" {"none"}else{&p.thinking}}));
    Ok(serde_json::to_vec(&filtered)?)
}

fn forward(req: &mut Request, p: &Profile, key: Option<&str>) -> Result<ureq::Response> {
    let data = payload(req, p)?;
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .redirects(0)
        .timeout(Duration::from_secs(p.seconds.into()))
        .build();
    let mut request = agent
        .post(&format!("http://127.0.0.1:{}/v1/chat/completions", p.port))
        .set("Content-Type", "application/json");
    if let Some(key) = key {
        request = request.set("Authorization", &format!("Bearer {key}"))
    }
    let response = request
        .send_bytes(&data)
        .map_err(|_| anyhow::anyhow!("推論失敗"))?;
    ensure!(response.status() == 200, "推論失敗");
    Ok(response)
}

pub(super) fn managed(
    dir: &Path,
    p: &Profile,
    pid: u32,
    budget: Arc<AtomicU32>,
) -> Result<Arc<()>> {
    let server =
        Server::http_unix(&dir.join("api")).map_err(|_| anyhow::anyhow!("中継を開始できません"))?;
    write_new(&dir.join("managed"), b"", 0o600)?;
    let guard = Arc::new(());
    let active = Arc::downgrade(&guard);
    let p = p.clone();
    std::thread::spawn(move || {
        while active.strong_count() > 0 {
            let mut req = match server.recv_timeout(Duration::from_millis(100)) {
                Ok(Some(req)) => req,
                Ok(None) => continue,
                Err(_) => break,
            };
            if budget
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_err()
            {
                let _ = req.respond(Response::empty(400));
                continue;
            }
            let result = payload(&mut req, &p).and_then(|data| {
                ensure!(active.strong_count() > 0, "終了済み");
                servers::request(&p, pid, "/v1/chat/completions", Some(&data))
            });
            if let Ok(reader) = result {
                let header = Header::from_bytes("Content-Type", "text/event-stream").unwrap();
                let _ = req.respond(Response::new(200.into(), vec![header], reader, None, None));
            } else {
                let _ = req.respond(Response::empty(403));
            }
        }
    });
    Ok(guard)
}

pub(super) fn start(
    dir: &Path,
    p: Arc<Profile>,
    notify: impl Fn(bool) + Send + 'static,
) -> Result<Arc<AtomicU32>> {
    let key = p
        .vault_item
        .as_deref()
        .map(|id| {
            let local = PathBuf::from(env::var_os("HOME").context("HOME が必要です")?)
                .join(".local/bin/bw");
            let bw = if local.is_file() {
                local
            } else {
                PathBuf::from("/usr/bin/bw")
            };
            password(&bw, id, fs::File::open("/dev/tty")?.into())
        })
        .transpose()?;
    let server = Server::http_unix(&dir.join("api"))
        .map_err(|_| anyhow::anyhow!("推論経路の初期化に失敗しました"))?;
    let remaining = Arc::new(AtomicU32::new(p.requests));
    let counter = remaining.clone();
    // 許可した要求だけを直列に転送する。推論中も受付側は超過分に応答できる。
    let (tx, rx) = std::sync::mpsc::channel::<Request>();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let accepted = counter
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok();
            notify(accepted);
            if !accepted {
                let _ = req.respond(Response::empty(400));
            } else if tx.send(req).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        for mut req in rx {
            match forward(&mut req, &p, key.as_deref()) {
                Ok(response) => {
                    let header = Header::from_bytes("Content-Type", "text/event-stream").unwrap();
                    let _ = req.respond(Response::new(
                        200.into(),
                        vec![header],
                        response.into_reader(),
                        None,
                        None,
                    ));
                }
                Err(_) => {
                    let _ = req.respond(Response::empty(403));
                }
            }
        }
    });
    Ok(remaining)
}

#[cfg(test)]
#[test]
fn request_limit_keeps_last_response_and_rejects_extra_without_forwarding() -> Result<()> {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::Mutex,
        thread,
    };

    let dir = tempfile::tempdir()?;
    let upstream = Server::http("127.0.0.1:0").unwrap();
    let port = upstream.server_addr().to_ip().unwrap().port();
    let profile = Arc::new(Profile {
        port,
        model: "sample".into(),
        context: 8192,
        output: 512,
        reserve: 1024,
        recent: 2048,
        requests: 1,
        seconds: 5,
        thinking: "off".into(),
        vault_item: None,
    });
    let notifications = Arc::new(Mutex::new(Vec::new()));
    let observed = notifications.clone();
    let remaining = start(dir.path(), profile, move |accepted| {
        observed.lock().unwrap().push(accepted);
    })?;

    fn post(socket: &Path) -> Result<String> {
        let body = r#"{"model":"sample","stream":true,"messages":[{"content":[]}] }"#;
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    let socket = dir.path().join("api");
    let client = thread::spawn(move || post(&socket));
    let pending = upstream
        .recv_timeout(Duration::from_secs(5))?
        .context("許可リクエストが届きませんでした")?;
    assert_eq!(pending.url(), "/v1/chat/completions");
    assert_eq!(remaining.load(Ordering::Relaxed), 0);

    // 許可済みの応答を保留したまま、次の要求を拒否できること。
    let excess = post(&dir.path().join("api"))?;
    assert!(excess.starts_with("HTTP/1.1 400"), "{excess}");
    pending.respond(Response::from_string("last response"))?;
    let last = client.join().unwrap()?;
    assert!(last.starts_with("HTTP/1.1 200"), "{last}");
    assert!(last.contains("last response"), "{last}");
    assert_eq!(remaining.load(Ordering::Relaxed), 0);
    assert_eq!(*notifications.lock().unwrap(), vec![true, false]);
    assert!(upstream.recv_timeout(Duration::from_millis(200))?.is_none());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "00000000-0000-0000-0000-000000000001";

    #[test]
    fn fake_vault_is_scoped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bw = dir.path().join("bw");
        write_new(
            &bw,
            br#"#!/bin/sh
set -eu
case "$1" in
unlock)
    test -z "${BW_SESSION:-}"
    printf 'synthetic-session'
    ;;
get)
    test "$BW_SESSION" = synthetic-session
    test "$2" = item
    printf '{"id":"%s","login":{"password":"synthetic-value"}}' "$3"
    ;;
*) exit 1 ;;
esac
"#,
            0o700,
        )?;
        assert_eq!(password(&bw, ID, Stdio::null())?, "synthetic-value");
        let locked = dir.path().join("locked");
        write_new(
            &locked,
            b"#!/bin/sh\necho synthetic-value >&2\nexit 1\n",
            0o700,
        )?;
        let failure = password(&locked, ID, Stdio::null()).unwrap_err();
        assert!(!failure.to_string().contains("synthetic"));
        assert!(password(&bw, "ambiguous", Stdio::null()).is_err());
        assert!(
            extract(
                br#"{"id":"other","login":{"password":"synthetic-value"}}"#,
                ID
            )
            .is_err()
        );
        assert!(extract(br#"{}"#, ID).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn only_configured_text_inference_is_forwarded() -> Result<()> {
    use std::thread;
    let server = Server::http("127.0.0.1:0").unwrap();
    let address = server.server_addr().to_ip().unwrap();
    let upstream = Server::http("127.0.0.1:0").unwrap();
    let port = upstream.server_addr().to_ip().unwrap().port();
    let p = Profile {
        port,
        model: "sample".into(),
        context: 8192,
        output: 512,
        reserve: 1024,
        recent: 2048,
        requests: 5,
        seconds: 5,
        thinking: "off".into(),
        vault_item: None,
    };
    let worker = thread::spawn(move || {
        for mut req in server.incoming_requests().take(4) {
            let ok = forward(&mut req, &p, Some("synthetic-key")).is_ok();
            req.respond(Response::empty(if ok { 200 } else { 403 }))
                .unwrap();
        }
    });
    let backend =
        thread::spawn(move || {
            let mut req = upstream
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(req.url(), "/v1/chat/completions");
            let mut text = String::new();
            req.as_reader().read_to_string(&mut text).unwrap();
            let data: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(data["max_tokens"], 512);
            assert!(data.get("extra").is_none());
            assert!(!text.contains("synthetic-key"));
            assert!(
                req.headers().iter().any(|h| h.field.equiv("Authorization")
                    && h.value.as_str() == "Bearer synthetic-key")
            );
            req.respond(Response::empty(200)).unwrap();
        });
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .timeout(Duration::from_secs(5))
        .build();
    for (path, model, content, allow) in [
        ("models/load", "sample", "[]", false),
        ("v1/chat/completions", "other", "[]", false),
        (
            "v1/chat/completions",
            "sample",
            r#"[{"type":"image_url"}]"#,
            false,
        ),
        ("v1/chat/completions", "sample", "[]", true),
    ] {
        let body = format!(
            r#"{{"model":"{model}","stream":true,"messages":[{{"content":{content}}}],"extra":"ignored","max_tokens":65536}}"#
        );
        let response = agent
            .post(&format!("http://{address}/{path}"))
            .send_string(&body);
        assert_eq!(response.is_ok(), allow);
    }
    backend.join().unwrap();
    worker.join().unwrap();
    Ok(())
}
