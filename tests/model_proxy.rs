mod support;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use anyhow::{ensure, Context as _, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use support::fake_http::{serve, Response};

struct Proxy(Child);

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_proxy(
    upstream: SocketAddr,
    metadata: SocketAddr,
) -> Result<(Proxy, BufReader<std::process::ChildStdout>, u16)> {
    let mut proxy = Proxy(
        Command::new(env!("CARGO_BIN_EXE_ctx"))
            .args([
                "model-proxy",
                "--listen",
                "127.0.0.1:0",
                "--upstream",
                &format!("http://{upstream}"),
            ])
            .env("GCE_METADATA_HOST", metadata.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let mut stdout = BufReader::new(proxy.0.stdout.take().context("proxy stdout")?);
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    let port: u16 = line
        .trim()
        .parse()
        .context("first line must contain only the bound port")?;
    Ok((proxy, stdout, port))
}

#[test]
fn model_proxy_refuses_a_non_loopback_listener() -> Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args([
            "model-proxy",
            "--listen",
            "0.0.0.0:0",
            "--upstream",
            "http://127.0.0.1:9",
        ])
        .output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("loopback"));
    assert_eq!(result.stdout.as_slice(), b"");
    Ok(())
}

#[test]
fn model_proxy_replaces_headers_refreshes_on_401_and_reuses_fresh_tokens() -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let tokens = Arc::new(
        [3600, 240, 3600, 3600, 3600]
            .into_iter()
            .enumerate()
            .map(|(index, lifetime)| {
                let claims =
                    URL_SAFE_NO_PAD.encode(serde_json::json!({"exp": now + lifetime}).to_string());
                format!("fixture.{claims}.token{}", index + 1)
            })
            .collect::<Vec<_>>(),
    );
    let counter = Arc::new(AtomicUsize::new(0));
    let minted = Arc::clone(&counter);
    let payloads = Arc::clone(&tokens);
    let metadata = serve("proxy metadata", move |request, _| {
        ensure!(request.target == "/computeMetadata/v1/instance/service-accounts/default/identity?audience=model-gateway-gce&format=full");
        ensure!(request.headers.get("metadata-flavor").map(String::as_str) == Some("Google"));
        let n = minted.fetch_add(1, Ordering::SeqCst);
        let token = payloads.get(n).context("unexpected extra mint")?;
        Ok(Response::json(200, token))
    })?;
    let sent = Arc::new(AtomicUsize::new(0));
    let received = Arc::clone(&sent);
    let upstream = serve("proxy gateway", move |request, body| {
        let n = received.fetch_add(1, Ordering::SeqCst) + 1;
        let index = match n {
            1..=3 => n - 1,
            4 => 2,
            5 => 3,
            6 => 4,
            _ => anyhow::bail!("unexpected extra upstream request"),
        };
        let expected = tokens.get(index).context("expected model token")?;
        ensure!(request.method == "POST" && request.target == "/v1/messages?stream=1");
        ensure!(body == b"firstsecond");
        ensure!(request.headers.get("authorization") == Some(&format!("Bearer {expected}")));
        ensure!(request.headers.get("x-api-key") == Some(expected));
        ensure!(!request.headers.values().any(|v| v.contains("old-key")));
        if matches!(n, 1 | 4 | 5) {
            return Ok(Response::json(401, "expired"));
        }
        Ok(Response::json(200, "data: 1data: 2"))
    })?;
    let (mut proxy, mut stdout, port) = start_proxy(upstream, metadata)?;
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    for (status, body) in [
        (200, "data: 1data: 2"),
        (200, "data: 1data: 2"),
        (401, "expired"),
        (200, "data: 1data: 2"),
    ] {
        let reply = http
            .post(format!("http://127.0.0.1:{port}/v1/messages?stream=1"))
            .header("Authorization", "Bearer old-key")
            .header("x-api-key", "old-key")
            .body("firstsecond")
            .send()?;
        assert_eq!(reply.status(), status);
        assert_eq!(reply.text()?, body);
    }
    assert_eq!(counter.load(Ordering::SeqCst), 5);
    assert_eq!(sent.load(Ordering::SeqCst), 6);
    proxy.0.kill()?;
    proxy.0.wait()?;
    let mut output = String::new();
    stdout.read_to_string(&mut output)?;
    proxy
        .0
        .stderr
        .take()
        .context("proxy stderr")?
        .read_to_string(&mut output)?;
    assert!(!output.contains(".token") && !output.contains("old-key"));
    Ok(())
}

#[test]
fn model_proxy_streams_request_and_response_before_either_body_ends() -> Result<()> {
    let exp = chrono::Utc::now().timestamp() + 3600;
    let claims = URL_SAFE_NO_PAD.encode(serde_json::json!({"exp": exp}).to_string());
    let metadata = serve("stream fixture metadata", move |_, _| {
        Ok(Response::json(200, format!("fixture.{claims}.token")))
    })?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let upstream = listener.local_addr()?;
    let (first_request_tx, first_request_rx) = std::sync::mpsc::channel();
    let (first_response_tx, first_response_rx) = std::sync::mpsc::channel();
    let wait = Duration::from_secs(5);
    let gateway = std::thread::spawn(move || -> Result<()> {
        let (socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(wait))?;
        let mut socket = BufReader::new(socket);
        read_headers(&mut socket)?;
        let mut chunk = [0; 3];
        socket.read_exact(&mut chunk)?;
        ensure!(chunk == *b"abc");
        first_request_tx.send(())?;
        socket.read_exact(&mut chunk)?;
        ensure!(chunk == *b"def");
        socket
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n123")?;
        first_response_rx.recv_timeout(wait)?;
        socket.get_mut().write_all(b"456")?;
        Ok(())
    });
    let (_proxy, _stdout, port) = start_proxy(upstream, metadata)?;
    let socket = TcpStream::connect(("127.0.0.1", port))?;
    socket.set_read_timeout(Some(wait))?;
    let mut socket = BufReader::new(socket);
    socket.get_mut().write_all(
        b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 6\r\n\r\nabc",
    )?;
    first_request_rx
        .recv_timeout(wait)
        .context("gateway must see the first chunk before the client sends the rest")?;
    socket.get_mut().write_all(b"def")?;
    read_headers(&mut socket)?;
    let mut chunk = [0; 3];
    socket.read_exact(&mut chunk)?;
    assert_eq!(chunk, *b"123");
    first_response_tx.send(())?;
    socket.read_exact(&mut chunk)?;
    assert_eq!(chunk, *b"456");
    gateway
        .join()
        .map_err(|_| anyhow::anyhow!("stream fixture panicked"))??;
    Ok(())
}

fn read_headers(socket: &mut impl std::io::BufRead) -> Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        ensure!(
            socket.read_line(&mut line)? != 0,
            "connection ended before headers"
        );
        if line == "\r\n" {
            return Ok(());
        }
    }
}

#[test]
fn model_proxy_replays_the_whole_upload_after_an_early_401() -> Result<()> {
    let exp = chrono::Utc::now().timestamp() + 3600;
    let claims = URL_SAFE_NO_PAD.encode(serde_json::json!({"exp": exp}).to_string());
    let metadata = serve("early refusal metadata", move |_, _| {
        Ok(Response::json(200, format!("fixture.{claims}.token")))
    })?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let upstream = listener.local_addr()?;
    let (rejected_tx, rejected_rx) = std::sync::mpsc::channel();
    let wait = Duration::from_secs(5);
    let gateway = std::thread::spawn(move || -> Result<()> {
        let (socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(wait))?;
        let mut socket = BufReader::new(socket);
        read_headers(&mut socket)?;
        let mut first = [0; 3];
        socket.read_exact(&mut first)?;
        ensure!(first == *b"abc");
        socket.get_mut().write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        drop(socket);
        rejected_tx.send(())?;
        let (socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(wait))?;
        let mut socket = BufReader::new(socket);
        read_headers(&mut socket)?;
        let mut replay = [0; 6];
        socket.read_exact(&mut replay)?;
        ensure!(replay == *b"abcdef");
        socket
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")?;
        Ok(())
    });
    let (_proxy, _stdout, port) = start_proxy(upstream, metadata)?;
    let socket = TcpStream::connect(("127.0.0.1", port))?;
    socket.set_read_timeout(Some(wait))?;
    let mut socket = BufReader::new(socket);
    socket.get_mut().write_all(
        b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 6\r\n\r\nabc",
    )?;
    rejected_rx.recv_timeout(wait)?;
    socket.get_mut().write_all(b"def")?;
    let mut status = String::new();
    socket.read_line(&mut status)?;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    read_headers(&mut socket)?;
    let mut response = [0; 2];
    socket.read_exact(&mut response)?;
    assert_eq!(response, *b"ok");
    gateway
        .join()
        .map_err(|_| anyhow::anyhow!("refusal fixture panicked"))??;
    Ok(())
}
