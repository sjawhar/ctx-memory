//! A tiny HTTP server for tests: canned answers per path, and a record of what was asked.
//!
//! The identity, credential and GitHub paths all talk to HTTP services. The tests drive the
//! real client code against this, so the request a service would receive is asserted rather
//! than assumed.
//!
//! [`serve`] is the transport every fake in this tree shares: it reads one request into a
//! [`Recorded`], hands it to the fake's routing, and writes the [`Response`] back. A fake is
//! only its routing.

#![allow(dead_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, Context as _, Result};

/// One request the fake server received.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    /// The full request target, query string and all, exactly as it arrived.
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: String,
    /// When the whole request had arrived.
    pub at: Instant,
}

/// One answer: a status, its headers and the body. The transport adds `Content-Length` unless
/// supplied, and `Connection: close`.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// A JSON answer.
    #[must_use]
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into().into_bytes(),
        }
    }

    /// This answer with one more header.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// The Messages API's `400` to a request it does not take, or `None`: one that sets a sampling
/// parameter, which newer models refuse, or that leaves a tool call of an earlier answer without
/// its result in the next message. Every fake Messages API answers with it.
pub fn messages_refusal(request: &serde_json::Value) -> Option<Response> {
    use serde_json::Value;
    let sampling = ["temperature", "top_p", "top_k"]
        .into_iter()
        .find(|name| request.get(name).is_some())
        .map(|name| format!("{name} is not supported"));
    let ids = |message: Option<&Value>, kind: &str, id: &str| -> Vec<Value> {
        message
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some(kind))
            .filter_map(|block| block.get(id).cloned())
            .collect()
    };
    let unanswered = || {
        let messages = request.get("messages")?.as_array()?;
        messages.iter().enumerate().find_map(|(at, message)| {
            let results = ids(messages.get(at + 1), "tool_result", "tool_use_id");
            ids(Some(message), "tool_use", "id")
                .into_iter()
                .find(|call| !results.contains(call))
                .map(|call| format!("messages.{at}: {call} has no tool_result after it"))
        })
    };
    let message = sampling.or_else(unanswered)?;
    let body = serde_json::json!({"type": "error", "error": {
        "type": "invalid_request_error", "message": message
    }});
    Some(Response::json(400, body.to_string()))
}

/// Binds a loopback port and answers each connection on its own thread until the test process
/// exits. `route` gets the request and the exact bytes of its body; when it fails, the
/// connection closes without an answer.
///
/// # Errors
///
/// Returns an error when the port cannot be bound.
pub fn serve<F>(name: &str, route: F) -> Result<SocketAddr>
where
    F: Fn(&Recorded, &[u8]) -> Result<Response> + Send + Sync + 'static,
{
    serve_with_tls(name, None, route)
}

pub fn serve_with_tls<F>(
    name: &str,
    tls: Option<Arc<rustls::ServerConfig>>,
    route: F,
) -> Result<SocketAddr>
where
    F: Fn(&Recorded, &[u8]) -> Result<Response> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").with_context(|| format!("binding {name}"))?;
    let address = listener.local_addr()?;
    let route = Arc::new(route);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let route = Arc::clone(&route);
            let tls = tls.clone();
            std::thread::spawn(move || {
                let _ = exchange(stream, tls, route.as_ref());
            });
        }
    });
    Ok(address)
}

fn exchange<F>(stream: TcpStream, tls: Option<Arc<rustls::ServerConfig>>, route: &F) -> Result<()>
where
    F: Fn(&Recorded, &[u8]) -> Result<Response>,
{
    if let Some(tls) = tls {
        stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let mut stream = rustls::StreamOwned::new(rustls::ServerConnection::new(tls)?, stream);
        answer_once(&mut stream, route)?;
        stream.conn.send_close_notify();
        stream.flush()?;
        return Ok(());
    }
    answer_once(stream, route)
}

fn answer_once<F>(mut stream: impl Read + Write, route: &F) -> Result<()>
where
    F: Fn(&Recorded, &[u8]) -> Result<Response>,
{
    let Some((request, body)) = read_request(&mut stream)? else {
        return Ok(());
    };
    let response = route(&request, &body)?;
    write_response(&mut stream, &response)
}

/// Reads one request, or `None` when the client closed the connection without sending one.
fn read_request(stream: impl Read) -> Result<Option<(Recorded, Vec<u8>)>> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_lowercase(), value.trim().to_owned());
        }
    }
    let body = read_body(&mut reader, &headers)?;
    let path = target
        .split('?')
        .next()
        .unwrap_or(target.as_str())
        .to_owned();
    let request = Recorded {
        method,
        path,
        target,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
        at: Instant::now(),
    };
    Ok(Some((request, body)))
}

/// Reads the request body, which a client sends either with a length or, as git does, in
/// chunks.
fn read_body(reader: &mut impl BufRead, headers: &HashMap<String, String>) -> Result<Vec<u8>> {
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        let mut body = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let size = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            if size == 0 {
                // The trailing CRLF of the last chunk.
                let mut end = String::new();
                let _ = reader.read_line(&mut end);
                break;
            }
            let mut chunk = vec![0_u8; size];
            reader.read_exact(&mut chunk)?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0_u8; 2];
            reader.read_exact(&mut crlf)?;
        }
        return Ok(body);
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }
    Ok(body)
}

fn write_response(stream: &mut impl Write, response: &Response) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason(response.status)
    );
    for (name, value) in &response.headers {
        write!(head, "{name}: {value}\r\n")?;
    }
    if !response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        write!(head, "Content-Length: {}\r\n", response.body.len())?;
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()?;
    Ok(())
}

const fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// One answer queued for a path: a reply, a reply held back first, or a connection closed with
/// no answer at all.
#[derive(Clone)]
enum Answer {
    Reply(Response),
    /// The reply, written only once this long has passed since the request arrived: what a
    /// client sees from a server that is slow to start its request, as one waiting for its
    /// index or its tree is.
    Held(std::time::Duration, Response),
    /// The connection closes once the request is read, before any status: what a client sees
    /// when the network drops its request.
    HangUp,
}

#[derive(Default)]
struct Shared {
    /// The answers queued per path; the last one repeats.
    routes: HashMap<String, Vec<Answer>>,
    requests: Vec<Recorded>,
}

/// A loopback HTTP server that answers the paths a test registers.
pub struct FakeHttp {
    address: SocketAddr,
    shared: Arc<Mutex<Shared>>,
}

impl FakeHttp {
    /// Binds a loopback port and serves until the test process exits.
    ///
    /// # Errors
    ///
    /// Returns an error when the port cannot be bound.
    pub fn start() -> Result<Self> {
        Self::start_with_tls(None)
    }

    pub fn start_tls(config: rustls::ServerConfig) -> Result<Self> {
        Self::start_with_tls(Some(Arc::new(config)))
    }

    fn start_with_tls(tls: Option<Arc<rustls::ServerConfig>>) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let serving = Arc::clone(&shared);
        let address = serve_with_tls("the fake server", tls, move |request, _| {
            answer(&serving, request)
        })?;
        Ok(Self { address, shared })
    }

    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Answers `path` with `body` as JSON, replacing any earlier answer.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn json(&self, path: &str, status: u16, body: &str) -> Result<()> {
        self.json_with_headers(path, status, &[], body)
    }

    /// Adds one more answer for `path`, used after the answers already queued.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn then_json(&self, path: &str, status: u16, body: &str) -> Result<()> {
        self.then_json_with_headers(path, status, &[], body)
    }

    /// Answers `path` with `body` and these response headers, replacing any earlier answer.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn json_with_headers(
        &self,
        path: &str,
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<()> {
        let mut shared = self.lock()?;
        shared.routes.insert(
            path.to_owned(),
            vec![Answer::Reply(canned(status, headers, body))],
        );
        Ok(())
    }

    /// Closes every connection that asks for `path` without answering, replacing any earlier
    /// answer: the client gets no status and no body, as when the network drops its request.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn hang_up(&self, path: &str) -> Result<()> {
        let mut shared = self.lock()?;
        shared.routes.insert(path.to_owned(), vec![Answer::HangUp]);
        Ok(())
    }

    /// Answers `path` with `body` as JSON only once `held` has passed since the request
    /// arrived, replacing any earlier answer: a client whose own timeout is shorter gives up
    /// on it first. Answers added after it with [`FakeHttp::then_json`] answer the next
    /// requests at once.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn held_json(
        &self,
        path: &str,
        held: std::time::Duration,
        status: u16,
        body: &str,
    ) -> Result<()> {
        let mut shared = self.lock()?;
        shared.routes.insert(
            path.to_owned(),
            vec![Answer::Held(held, canned(status, &[], body))],
        );
        Ok(())
    }

    /// Adds one more held answer for `path`, used after the answers already queued: the reply
    /// is written only once `held` has passed since its request arrived.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn then_held_json(
        &self,
        path: &str,
        held: std::time::Duration,
        status: u16,
        body: &str,
    ) -> Result<()> {
        let mut shared = self.lock()?;
        shared
            .routes
            .entry(path.to_owned())
            .or_default()
            .push(Answer::Held(held, canned(status, &[], body)));
        Ok(())
    }

    /// Adds one more answer with headers for `path`, used after the answers already queued.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn then_json_with_headers(
        &self,
        path: &str,
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<()> {
        let mut shared = self.lock()?;
        shared
            .routes
            .entry(path.to_owned())
            .or_default()
            .push(Answer::Reply(canned(status, headers, body)));
        Ok(())
    }

    /// Every request the server received, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn requests(&self) -> Result<Vec<Recorded>> {
        Ok(self.lock()?.requests.clone())
    }

    /// How many requests arrived for one path.
    ///
    /// # Errors
    ///
    /// Returns an error when the shared state is poisoned.
    pub fn hits(&self, path: &str) -> Result<usize> {
        Ok(self
            .requests()?
            .iter()
            .filter(|request| request.path == path)
            .count())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Shared>> {
        self.shared
            .lock()
            .map_err(|_| anyhow!("the fake server's state was poisoned"))
    }
}

/// Records the request and answers with the next answer queued for its path. A hang-up is an
/// error, on which [`serve`] closes the connection without writing anything. A held answer is
/// waited out with the state free, so other requests are answered meanwhile.
fn answer(shared: &Mutex<Shared>, request: &Recorded) -> Result<Response> {
    let queued = {
        let mut state = shared
            .lock()
            .map_err(|_| anyhow!("the fake server's state was poisoned"))?;
        state.requests.push(request.clone());
        match state.routes.get_mut(&request.path) {
            Some(answers) if answers.len() > 1 => Some(answers.remove(0)),
            Some(answers) => answers.first().cloned(),
            None => None,
        }
    };
    match queued {
        Some(Answer::Reply(response)) => Ok(response),
        Some(Answer::Held(held, response)) => {
            std::thread::sleep(held.saturating_sub(request.at.elapsed()));
            Ok(response)
        }
        Some(Answer::HangUp) => Err(anyhow!("hanging up on {}", request.path)),
        None => Ok(Response::json(
            404,
            format!("{{\"error\":\"no answer for {}\"}}", request.path),
        )),
    }
}

fn canned(status: u16, headers: &[(&str, &str)], body: &str) -> Response {
    headers
        .iter()
        .fold(Response::json(status, body), |response, (name, value)| {
            response.header(name, value)
        })
}
