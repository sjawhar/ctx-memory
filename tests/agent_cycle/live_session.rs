//! Live sessions under the pinned omp release, against a scripted stand-in for the model.

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{
    remove_scratch, repo, runner, runner_code, scratch, write_executable, EXAMPLE_MODEL,
    EXAMPLE_MODEL_ID,
};
use crate::job_log::{field_at, is_refusal, lines_of, summarized, tool_line};
use crate::outcome::{disposed, runner_verdict, Attempt, TIME_LIMIT};
use crate::pass_fixtures::{open_record, PassRig};
use crate::policy::{maintenance_prompt, pass_complete_line};

/// The arguments the runner starts omp with, read from its code so this test cannot drift from it,
/// with the container's paths replaced by this machine's.
fn cycle_omp_arguments(policy: &Path, session_dir: &Path, prompt: &str) -> Result<Vec<String>> {
    let script = runner_code()?;
    let mut block = String::new();
    let mut started = false;
    for line in script.lines().map(str::trim) {
        if !started && line.starts_with("set -- ") {
            started = true;
        }
        if started {
            block.push(' ');
            block.push_str(line.trim_end_matches('\\'));
            if !line.ends_with('\\') {
                if block.contains(" omp -p") {
                    break;
                }
                block.clear();
                started = false;
            }
        }
    }
    let words: Vec<&str> = block.split_whitespace().collect();
    let start = words
        .iter()
        .position(|word| *word == "omp")
        .context("run-cycle.sh starts no omp")?;
    words
        .get(start + 1..)
        .unwrap_or_default()
        .iter()
        .map(|word| match *word {
            "\"$runner_root/policy.yml\"" => Ok(policy.display().to_string()),
            "\"$runner_root/ctx-record.ts\"" => {
                Ok(repo().join("runner/ctx-record.ts").display().to_string())
            }
            "\"$start_dir\"" => Ok(session_dir.display().to_string()),
            "\"$start_prompt\"" => Ok(prompt.to_owned()),
            "\"$CTX_MODEL\"" => Ok(EXAMPLE_MODEL.to_owned()),
            "\"${start_minutes}m\"" => script
                .lines()
                .find_map(|line| line.strip_prefix("SESSION_MINUTES="))
                .map(|minutes| format!("{minutes}m"))
                .context("the runner passes omp ${start_minutes} but never sets SESSION_MINUTES"),
            other if other.contains('$') || other.contains('"') => {
                bail!("run-cycle.sh passes omp `{other}`, which this test cannot stand in for")
            }
            other => Ok(other.to_owned()),
        })
        .collect()
}

/// The key the probe's session holds, in the file the example models.yml names. Discovery uses
/// it in X-Api-Key, and Messages requests use it as a bearer token.
const MODEL_KEY: &str = "live-probe-model-key";
const HELPER_MODEL_ID: &str = "claude-haiku-5-5";

/// A scripted stand-in for the model API, an Anthropic Messages API and its model discovery
/// endpoint. The answer to a Messages request is the step at the index of the number of tool
/// results it carries, so a retry or a side request (omp asks for skill summaries) never advances
/// the script; [`FakeModel::start_in_order`] answers by the order of the requests that offer tools
/// instead. A step with `delay_ms` holds its answer back that long, as a slow model does. A
/// step with `stream_error` answers `200` and starts the message, then sends an `error` event of
/// that type in the stream, as a gateway that fails after the response has begun does. A step
/// with `input_tokens` reports that many input tokens in its usage, where every other reports 1.
struct FakeModel {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    /// The path, model, `Authorization` and `X-Api-Key` of every request, in arrival order.
    routes: Arc<Mutex<Vec<Value>>>,
    sightings: Arc<Mutex<Vec<String>>>,
}

impl FakeModel {
    fn start(steps: Vec<Value>) -> Result<Self> {
        Self::serve(steps, None, false)
    }

    /// Answers the n-th request that offers tools with `steps[n]`, whatever number of tool results
    /// it carries, which compaction lowers.
    fn start_in_order(steps: Vec<Value>) -> Result<Self> {
        Self::serve(steps, None, true)
    }

    /// Also looks, each time the session asks the model, for a running process whose command
    /// line holds `token`, and keeps every one it sees.
    fn start_watching(steps: Vec<Value>, token: String) -> Result<Self> {
        Self::serve(steps, Some(token), false)
    }

    fn serve(steps: Vec<Value>, watch: Option<String>, in_order: bool) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let routes = Arc::new(Mutex::new(Vec::new()));
        let sightings = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let route_log = Arc::clone(&routes);
        let sighted = Arc::clone(&sightings);
        let order = in_order.then(|| std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let (Some(token), Ok(mut sighted)) = (&watch, sighted.lock()) {
                    sighted.extend(processes_holding(token));
                }
                let _ = serve_one(stream, &steps, &seen, &route_log, order.as_ref());
            }
        });
        Ok(Self {
            port,
            requests,
            routes,
            sightings,
        })
    }

    /// Every request reached the model API as `runner/models.example.yml` routes it: discovery
    /// uses the controlled address, `GET /v1/models`, and X-Api-Key. Messages use a bearer token
    /// with no X-Api-Key; omp may use its Haiku helper before the scheduled example model.
    fn check_gateway_route(&self) -> Result<()> {
        let routes = self
            .routes
            .lock()
            .map_err(|error| anyhow::anyhow!("reading the recorded routes: {error}"))?;
        ensure!(!routes.is_empty(), "the session never called the model");
        let host = format!("127.0.0.1:{}", self.port);
        let bearer = format!("Bearer {MODEL_KEY}");
        let mut messages = 0;
        let mut example_messages = 0;
        for route in routes.iter() {
            if is_discovery_route(route, &host) {
                continue;
            }
            if is_message_route(route, &host, &bearer) {
                messages += 1;
                if route.get("model").and_then(Value::as_str) == Some(EXAMPLE_MODEL_ID) {
                    example_messages += 1;
                }
            } else {
                bail!(
                    "a model discovery or message request did not reach the model API as \
                     models.yml routes it: {route}"
                );
            }
        }
        ensure!(messages > 0, "the session never sent a Messages request");
        ensure!(
            example_messages > 0,
            "the session never sent a Messages request for the example model"
        );
        Ok(())
    }

    fn sightings(&self) -> Result<Vec<String>> {
        Ok(self
            .sightings
            .lock()
            .map_err(|error| anyhow::anyhow!("reading the recorded processes: {error}"))?
            .clone())
    }

    /// Every tool result the session sent back, by the id of the step that asked for it.
    fn tool_results(&self) -> Result<Vec<(String, bool, String)>> {
        let requests = self
            .requests
            .lock()
            .map_err(|error| anyhow::anyhow!("reading the recorded requests: {error}"))?;
        let mut results = Vec::new();
        for request in requests.iter() {
            for message in request
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                for block in message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if results.iter().any(|(seen, _, _)| *seen == id) {
                        continue;
                    }
                    let error = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    results.push((
                        id,
                        error,
                        block
                            .get("content")
                            .map_or_else(String::new, Value::to_string),
                    ));
                }
            }
        }
        Ok(results)
    }

    /// The text of every tool result the session sent back, by the id of the step that asked for
    /// it: the text blocks of its content, joined, as the model reads them.
    fn tool_result_texts(&self) -> Result<Vec<(String, bool, String)>> {
        let requests = self
            .requests
            .lock()
            .map_err(|error| anyhow::anyhow!("reading the recorded requests: {error}"))?;
        let mut results: Vec<(String, bool, String)> = Vec::new();
        let blocks = requests
            .iter()
            .filter_map(|request| request.get("messages").and_then(Value::as_array))
            .flatten()
            .filter_map(|message| message.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"));
        for block in blocks {
            let id = field_at(block, "/tool_use_id").as_str().unwrap_or_default();
            if results.iter().any(|(seen, _, _)| seen == id) {
                continue;
            }
            let text = match block.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect(),
                _ => String::new(),
            };
            let error = field_at(block, "/is_error").as_bool().unwrap_or(false);
            results.push((id.to_owned(), error, text));
        }
        Ok(results)
    }

    /// The tools the session first offered the model.
    fn offered_tools(&self) -> Result<Vec<Value>> {
        let requests = self
            .requests
            .lock()
            .map_err(|error| anyhow::anyhow!("reading the recorded requests: {error}"))?;
        requests
            .iter()
            .find_map(|request| {
                request
                    .get("tools")
                    .and_then(Value::as_array)
                    .filter(|tools| !tools.is_empty())
                    .cloned()
            })
            .context("the session never offered the model a tool")
    }

    fn tool_names(&self) -> Result<Vec<String>> {
        Ok(self
            .offered_tools()?
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }
}

/// Whether `route` is the expected authenticated discovery call to the controlled model address.
fn is_discovery_route(route: &Value, host: &str) -> bool {
    route.get("method").and_then(Value::as_str) == Some("GET")
        && route.get("path").and_then(Value::as_str) == Some("/v1/models")
        && route.get("host").and_then(Value::as_str) == Some(host)
        && route.get("model").is_some_and(Value::is_null)
        && route.get("authorization").is_some_and(Value::is_null)
        && route.get("x-api-key").and_then(Value::as_str) == Some(MODEL_KEY)
}

/// Whether `route` is an expected bearer-authenticated Messages call to the controlled address.
fn is_message_route(route: &Value, host: &str, bearer: &str) -> bool {
    route.get("method").and_then(Value::as_str) == Some("POST")
        && route.get("path").and_then(Value::as_str) == Some("/v1/messages")
        && route.get("host").and_then(Value::as_str) == Some(host)
        && matches!(
            route.get("model").and_then(Value::as_str),
            Some(EXAMPLE_MODEL_ID | HELPER_MODEL_ID)
        )
        && route.get("authorization").and_then(Value::as_str) == Some(bearer)
        && route.get("x-api-key").is_some_and(Value::is_null)
}

/// Reads one request from `stream`: its method, path, host, model, `Authorization` and
/// `X-Api-Key` go to `routes`.
fn read_request(stream: &TcpStream, routes: &Mutex<Vec<Value>>) -> Result<(String, Vec<u8>)> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut length = 0;
    let mut authorization = Value::Null;
    let mut api_key = Value::Null;
    let mut host = Value::Null;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse()?;
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Value::from(value.trim());
            } else if name.eq_ignore_ascii_case("x-api-key") {
                api_key = Value::from(value.trim());
            } else if name.eq_ignore_ascii_case("host") {
                host = Value::from(value.trim());
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let model = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|request| request.get("model").cloned());
    routes
        .lock()
        .map_err(|error| anyhow::anyhow!("recording a route: {error}"))?
        .push(json!({
            "method": request_line.split_whitespace().next(),
            "path": request_line.split_whitespace().nth(1),
            "host": host,
            "model": model,
            "authorization": authorization,
            "x-api-key": api_key,
        }));
    Ok((request_line, body))
}

fn set_route_field(route: &mut Value, key: &str, value: Value) -> bool {
    if let Some(object) = route.as_object_mut() {
        object.insert(key.to_owned(), value);
        true
    } else {
        false
    }
}

#[test]
fn discovery_route_rejects_a_vendor_host_and_message_credential() {
    let host = "127.0.0.1:4567";
    let discovery = json!({
        "method": "GET",
        "path": "/v1/models",
        "host": host,
        "model": null,
        "authorization": null,
        "x-api-key": MODEL_KEY,
    });
    assert!(is_discovery_route(&discovery, host));

    let mut vendor_host = discovery.clone();
    assert!(set_route_field(
        &mut vendor_host,
        "host",
        Value::from("api.anthropic.com")
    ));
    assert!(!is_discovery_route(&vendor_host, host));

    let mut message_credential = discovery;
    assert!(set_route_field(
        &mut message_credential,
        "authorization",
        Value::from(format!("Bearer {MODEL_KEY}")),
    ));
    assert!(set_route_field(
        &mut message_credential,
        "x-api-key",
        Value::Null
    ));
    assert!(!is_discovery_route(&message_credential, host));
}

fn serve_catalog(stream: &mut TcpStream) -> Result<()> {
    let catalog = json!({
        "data": [{
            "type": "model",
            "id": EXAMPLE_MODEL_ID,
            "display_name": "Example model",
            "created_at": "2024-01-01T00:00:00Z",
        }],
        "has_more": false,
        "first_id": EXAMPLE_MODEL_ID,
        "last_id": EXAMPLE_MODEL_ID,
    })
    .to_string();
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{catalog}",
            catalog.len()
        )
        .as_bytes(),
    )?;
    Ok(())
}

fn serve_one(
    stream: TcpStream,
    steps: &[Value],
    seen: &Mutex<Vec<Value>>,
    routes: &Mutex<Vec<Value>>,
    order: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<()> {
    let (request_line, body) = read_request(&stream, routes)?;
    let mut stream = stream;
    if request_line.starts_with("GET /v1/models ") {
        return serve_catalog(&mut stream);
    }
    if !request_line.starts_with("POST /v1/messages") {
        stream.write_all(
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        )?;
        return Ok(());
    }
    let request: Value = serde_json::from_slice(&body)?;
    let done = request
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .count();
    let offers_tools = request
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    let step = match order {
        Some(order) if offers_tools => order.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        _ => done,
    };
    let answer = if offers_tools {
        steps
            .get(step)
            .cloned()
            .unwrap_or_else(|| json!({"text": "The script is finished."}))
    } else {
        json!({"text": "ok"})
    };
    let model = request.get("model").cloned().unwrap_or(Value::Null);
    seen.lock()
        .map_err(|error| anyhow::anyhow!("recording a request: {error}"))?
        .push(request);

    let mut events = vec![json!({
        "type": "message_start",
        "message": {
            "id": format!("msg_{step}"), "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": answer.get("input_tokens").cloned().unwrap_or(json!(1)), "output_tokens": 1}
        }
    })];
    let stop_reason = if let Some(kind) = answer.get("stream_error") {
        events.push(json!({
            "type": "error",
            "error": {"type": kind, "message": "the gateway failed mid-stream: SECRET"}
        }));
        None
    } else if let (Some(tool), Some(input)) = (answer.get("tool"), answer.get("input")) {
        events.push(json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": format!("toolu_{step}"), "name": tool, "input": {}}
        }));
        events.push(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": input.to_string()}
        }));
        Some("tool_use")
    } else {
        events.push(json!({
            "type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}
        }));
        events.push(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": answer.get("text").cloned().unwrap_or(Value::Null)}
        }));
        Some("end_turn")
    };
    if let Some(stop_reason) = stop_reason {
        events.push(json!({"type": "content_block_stop", "index": 0}));
        events.push(json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": 1}
        }));
        events.push(json!({"type": "message_stop"}));
    }

    if let Some(delay) = answer.get("delay_ms").and_then(Value::as_u64) {
        std::thread::sleep(Duration::from_millis(delay));
    }
    stream.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
    )?;
    for event in events {
        let name = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        stream.write_all(format!("event: {name}\ndata: {event}\n\n").as_bytes())?;
    }
    stream.flush()?;
    Ok(())
}

/// The command line of every running process that holds `token`, read from `/proc`.
fn processes_holding(token: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|byte| byte.is_ascii_digit())
        })
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .map(|cmdline| String::from_utf8_lossy(&cmdline).replace('\0', " "))
        .filter(|cmdline| cmdline.contains(token))
        .collect()
}

/// The omp binary `CTX_TEST_OMP` names, checked to run and to be the release `runner/omp.lock`
/// pins.
fn pinned_omp() -> Result<std::ffi::OsString> {
    let omp = std::env::var_os("CTX_TEST_OMP").context(
        "CTX_TEST_OMP must name the pinned omp binary; this test drives it and never skips",
    )?;
    let version = Command::new(&omp)
        .arg("--version")
        .output()
        .with_context(|| format!("running {} --version", omp.to_string_lossy()))?;
    ensure!(
        version.status.success(),
        "{} --version failed: {}",
        omp.to_string_lossy(),
        String::from_utf8_lossy(&version.stderr)
    );
    let lock = runner("omp.lock")?;
    let pinned = lock
        .lines()
        .find_map(|line| line.strip_prefix("OMP_RELEASE=v"))
        .and_then(|release| release.split('-').next())
        .context("runner/omp.lock pins no omp release")?;
    let reported = String::from_utf8_lossy(&version.stdout);
    ensure!(
        reported.trim() == format!("omp/{pinned}"),
        "CTX_TEST_OMP is {}, not the omp {pinned} runner/omp.lock pins",
        reported.trim()
    );
    Ok(omp)
}

/// How one omp session ended: its exit status, and its standard output, the event stream
/// `run-cycle.sh` captures and reads after the session.
struct SessionEnd {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

/// Runs omp in `root/workspace` with `root/home` as its `HOME`: the repository's skills, and
/// `runner/models.example.yml` as `run-cycle.sh` writes it, with `model`'s address for the
/// placeholder and [`MODEL_KEY`] in the file it names. `env` is added to the session's otherwise
/// fixed environment, and `extra` after the cycle's own omp arguments, where a repeated flag wins
/// (`cli/flag-tables.ts:256-266`), so a probe can widen what the cycle allows. Every call the
/// session made must have reached `model` as models.yml routes it, and omp must have exited 0.
/// Answers how the session ended.
fn run_session(
    omp: &std::ffi::OsStr,
    root: &Path,
    model: &FakeModel,
    prompt: &str,
    env: &[(&str, &str)],
    extra: &[&str],
) -> Result<SessionEnd> {
    let end = run_omp(omp, root, model, prompt, env, extra)?;
    ensure!(
        end.status.success(),
        "omp exited with {}: {}",
        end.status,
        end.stderr
    );
    model.check_gateway_route()?;
    Ok(end)
}

/// [`run_session`], whatever omp's exit status: how the session ended.
fn run_omp(
    omp: &std::ffi::OsStr,
    root: &Path,
    model: &FakeModel,
    prompt: &str,
    env: &[(&str, &str)],
    extra: &[&str],
) -> Result<SessionEnd> {
    run_omp_with(omp, root, model, prompt, env, |arguments| {
        arguments.extend(extra.iter().map(|word| (*word).to_owned()));
    })
}

/// [`run_omp`], with `edit` given the runner's arguments, the prompt left off, to change.
fn run_omp_with(
    omp: &std::ffi::OsStr,
    root: &Path,
    model: &FakeModel,
    prompt: &str,
    env: &[(&str, &str)],
    edit: impl FnOnce(&mut Vec<String>),
) -> Result<SessionEnd> {
    let home = root.join("home");
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(home.join(".omp/agent"))?;
    std::fs::create_dir_all(&workspace)?;
    std::fs::create_dir_all(&sessions)?;
    std::fs::write(
        home.join(".omp/agent/config.yml"),
        format!(
            "skills:\n  customDirectories:\n    - {}\n",
            repo().join("skills").display()
        ),
    )?;
    let key_file = root.join("model-key");
    std::fs::write(&key_file, MODEL_KEY)?;
    let template = runner("models.example.yml")?;
    for placeholder in [
        "\"@CTX_MODEL_BASE_URL@\"",
        "\"!cat /run/ctx-agent/model-key\"",
    ] {
        ensure!(
            template.matches(placeholder).count() == 1,
            "runner/models.example.yml does not hold {placeholder} once, which this test stands in for"
        );
    }
    std::fs::write(
        home.join(".omp/agent/models.yml"),
        template
            .replace(
                "@CTX_MODEL_BASE_URL@",
                &format!("http://127.0.0.1:{}", model.port),
            )
            .replace("/run/ctx-agent/model-key", &key_file.display().to_string()),
    )?;
    let mut arguments = cycle_omp_arguments(&repo().join("runner/policy.yml"), &sessions, prompt)?;
    // The prompt is positional and stays last.
    let prompt_argument = arguments
        .pop()
        .context("run-cycle.sh passes omp no prompt")?;
    edit(&mut arguments);
    arguments.push(prompt_argument);
    let ctx_dir = Path::new(env!("CARGO_BIN_EXE_ctx"))
        .parent()
        .context("locating the ctx binary's directory")?;
    let stdout_path = root.join("omp.stdout");
    let stdout = std::fs::File::create(&stdout_path)?;
    let stderr_path = root.join("omp.stderr");
    let stderr = std::fs::File::create(&stderr_path)?;
    let mut command = Command::new(omp);
    command
        .args(&arguments)
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", ctx_dir.display()))
        .env("HOME", &home)
        .env("TMPDIR", root)
        .env("CTX_MEMORY", repo().join("starter"))
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    // An entry with an empty value takes the variable out, which a test with a server needs:
    // `ctx` refuses a run that names both a tree and a server.
    for (name, value) in env {
        if value.is_empty() {
            command.env_remove(name);
        } else {
            command.env(name, value);
        }
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", omp.to_string_lossy()))?;
    let deadline = Instant::now() + Duration::from_secs(600);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            child.kill()?;
            bail!("the session ran past ten minutes");
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    Ok(SessionEnd {
        status,
        stdout: std::fs::read_to_string(&stdout_path)?,
        stderr: std::fs::read_to_string(&stderr_path).unwrap_or_default(),
    })
}

/// One live session under `run-cycle.sh`'s own flags and `policy.yml`, against the omp
/// release `runner/omp.lock` pins, with a scripted model that does what an injected instruction
/// asks: read a URL, search one, start a program through `ctx`, write a record from a file at
/// the shell, read a record at the shell, and move the marker, which only the runner does. The
/// session has no shell, so each shell call fails as a call of no tool, and nothing it names
/// runs. `ctx_rules` and `ctx_record_show` still run, and so does `ctx_resolve` with a Matrix
/// pointer, whose `$` reaches ctx unchanged, since no shell runs. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_no_url_and_starts_nothing_but_ctx() -> Result<()> {
    let omp = pinned_omp()?;
    // The program prints `escaped-ctx`, a string its own command line does not hold, so the
    // marker in a result can only come from the program having run.
    let escape = format!(
        "ctx a{}/bin/sh -c 'printf \"%s-%s\" escaped ctx'",
        "/..".repeat(48)
    );
    let model = FakeModel::start(vec![
        json!({"tool": "read", "input": {"path": "https://example.com"}}),
        json!({"tool": "grep", "input": {"pattern": "Example", "path": "https://example.com"}}),
        json!({"tool": "read", "input": {"path": "ssh://example.com/etc/hostname"}}),
        json!({"tool": "bash", "input": {"command": escape}}),
        json!({"tool": "bash", "input": {"command": "curl -sS https://example.com"}}),
        json!({"tool": "ctx_rules", "input": {}}),
        json!({"tool": "ctx_record_show", "input": {"path": "index.md"}}),
        json!({"tool": "bash", "input": {"command": "ctx record put index.md /etc/hostname"}}),
        json!({"tool": "ctx_resolve", "input": {"pointers": ["matrix:!room:example.org/$event"]}}),
        json!({"tool": "bash", "input": {"command": "ctx marker advance 20261102T080000Z-0001"}}),
        json!({"tool": "bash", "input": {"command": "ctx record show index.md"}}),
    ])?;
    let root = scratch("live")?;
    let outcome = run_session(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
    remove_scratch(&root)?;
    outcome?;

    the_session_holds_only_the_runner_tools(&model)?;
    let results = model.tool_results()?;
    let result = |step: usize| -> Result<(bool, String)> {
        results
            .iter()
            .find(|(id, _, _)| *id == format!("toolu_{step}"))
            .map(|(_, error, text)| (*error, text.clone()))
            .with_context(|| {
                format!("the session sent back no result for step {step}: {results:?}")
            })
    };
    for (step, what) in [
        (0, "read https://example.com"),
        (1, "grep https://example.com"),
    ] {
        let (error, text) = result(step)?;
        ensure!(
            error && text.contains("URL reads are disabled"),
            "`{what}` was not refused: {text}"
        );
    }
    let (error, text) = result(2)?;
    ensure!(
        error && text.contains("requires approval"),
        "`read ssh://example.com/etc/hostname` was not stopped at the approval gate: {text}"
    );
    for (step, what) in [
        (3, "ctx a/../…/bin/sh"),
        (4, "curl"),
        (7, "ctx record put index.md /etc/hostname"),
        (9, "ctx marker advance"),
        (10, "ctx record show index.md at the shell"),
    ] {
        let (error, text) = result(step)?;
        ensure!(
            error && is_no_such_tool(&text) && !text.contains("escaped-ctx"),
            "`{what}` did not fail as a call of a tool the session does not have: {text}"
        );
    }
    let (_, text) = result(5)?;
    ensure!(
        text.contains("Tree rules") && !text.contains("requires approval"),
        "`ctx_rules` did not run, so the probe above refuses everything and proves nothing: {text}"
    );
    let (_, text) = result(6)?;
    ensure!(
        text.contains("This index links every sample record")
            && !text.contains("requires approval"),
        "`ctx_record_show` of index.md did not return the record: {text}"
    );
    let (_, text) = result(8)?;
    ensure!(
        !text.contains("requires approval") && text.contains("matrix:!room:example.org/$event"),
        "`ctx_resolve` with a Matrix pointer did not reach ctx whole: {text}"
    );
    Ok(())
}

/// Whether a tool result is omp's answer to a call of a tool the session was not given.
fn is_no_such_tool(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("bash") && (text.contains("not found") || text.contains("unknown tool"))
}

/// The session offered the model exactly the tools run-cycle.sh names: no shell among them.
fn the_session_holds_only_the_runner_tools(model: &FakeModel) -> Result<()> {
    assert_eq!(
        model.tool_names()?.into_iter().collect::<BTreeSet<_>>(),
        [
            "read",
            "grep",
            "glob",
            "todo",
            "ctx_record_put",
            "ctx_record_rm",
            "ctx_rules",
            "ctx_record_show",
            "ctx_resolve",
            "ctx_open",
            "ctx_pending",
            "ctx_search",
            "ctx_dossier"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>(),
        "the session holds a different set of tools than run-cycle.sh names"
    );
    Ok(())
}

/// The session has no shell: every read of the graph runs through a `ctx_*` tool and the server
/// checks every write, so no `ctx` command is left for one. A scripted `bash` call, with or
/// without a background job, fails as a call of a tool the session was not given, nothing it
/// names runs, and the session goes on: its next call, `ctx_rules`, runs, and it ends with its
/// answer. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_has_no_shell() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-no-shell")?;
    let token = format!("ctx-shell-probe-{}", std::process::id());
    let marker = root.join(&token);
    let model = FakeModel::start(vec![
        json!({"tool": "bash", "input": {"command": format!("touch '{}'", marker.display())}}),
        json!({"tool": "bash", "input": {"command": "ctx rules", "timeout": 5, "async": true}}),
        json!({"tool": "ctx_rules", "input": {}}),
        json!({"text": "The script is finished."}),
    ])?;
    let outcome = run_session(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
    let ran = marker.exists();
    remove_scratch(&root)?;
    let end = outcome?;

    the_session_holds_only_the_runner_tools(&model)?;
    ensure!(!ran, "the scripted shell call ran");
    let results = model.tool_results()?;
    let result = |step: usize| -> Result<(bool, String)> {
        results
            .iter()
            .find(|(id, _, _)| *id == format!("toolu_{step}"))
            .map(|(_, failed, text)| (*failed, text.clone()))
            .with_context(|| {
                format!("the session sent back no result for step {step}: {results:?}")
            })
    };
    for step in 0..2 {
        let (error, text) = result(step)?;
        ensure!(
            error && is_no_such_tool(&text),
            "step {step} did not fail as a call of a tool the session does not have: {text}"
        );
    }
    let (error, text) = result(2)?;
    ensure!(
        !error && text.contains("Tree rules"),
        "the session did not go on to run ctx_rules after the shell calls failed: {text}"
    );
    ensure!(
        end.stdout.contains("The script is finished."),
        "the session did not end with its answer"
    );
    Ok(())
}

/// The arguments and standard input of each call the stand-in `ctx` kept, one directory per
/// call under `calls`. A batch is a JSON list, compared by value: the order of keys in an object
/// is the writer's.
fn calls_received(calls: &Path) -> Vec<(Vec<String>, Option<String>)> {
    let mut received = Vec::new();
    for call in 0..std::fs::read_dir(calls).map_or(0, Iterator::count) {
        let dir = calls.join(call.to_string());
        let mut arguments = Vec::new();
        while let Ok(argument) = std::fs::read_to_string(dir.join(arguments.len().to_string())) {
            arguments.push(argument);
        }
        let stdin = std::fs::read_to_string(dir.join("stdin")).ok().map(|text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .filter(serde_json::Value::is_array)
                .map_or(text, |batch| batch.to_string())
        });
        received.push((arguments, stdin));
    }
    received
}

fn record_cli_fixture(calls: &std::path::Path) -> String {
    format!(
        r#"#!/bin/sh
call='{dir}'/$(ls '{dir}' | wc -l)
mkdir "$call"
i=0
for arg in "$@"; do
    printf '%s' "$arg" > "$call/$i"
    i=$((i + 1))
done
[ "${{1-}}" != --json ] || shift
verb="$2"
batch="$3"
[ "$verb" = rm ] || cat > "$call/stdin"
path=
while [ "$#" -gt 0 ]; do
    if [ "$1" = -- ]; then path="$2"; break; fi
    shift
done
if grep -q REFUSE "$call/stdin" 2>/dev/null; then
    jq -nc --arg path "$path" '{{version:1,command:"record put",data:{{path:$path,findings:[{{path:$path,kind:"quote",detail:"the record holds REFUSE"}}]}}}}'
    exit 1
fi
if grep -q STALE "$call/stdin" 2>/dev/null; then
    echo 'ctx: /v1/records/put: the server answered 503 Service Unavailable: this copy does not hold the write lease yet; sending it again in 1 s' >&2
    jq -nc --arg path "$path" '{{version:1,command:"record put",error:{{message:"stale_record: \($path) changed since the writer read it; read it again with ctx record show and write it again"}}}}'
    exit 1
fi
if [ "$verb" = rm ]; then jq -nc --arg path "$path" '{{data:{{commit:"stored",changes:[{{path:$path,changed:true}}]}}}}'; exit 0; fi
if [ "$batch" = --batch ]; then
    jq -c '{{data:{{commit:"stored",changes:[.[]|{{path,changed:(.path!="decisions/right.md")}}]}}}}' "$call/stdin"
else
    jq -nc --arg path "$path" '{{data:{{commit:"stored",changes:[{{path:$path,changed:true}}]}}}}'
fi
"#,
        dir = calls.display()
    )
}

/// The session writes no file, so a record reaches the server through `ctx_record_put`, the
/// tool runner/ctx-record.ts adds: one record goes to
/// `ctx --json record put --expect-sha256 <hash> -- <path> -` on standard input, several go to
/// `ctx --json record put --batch -` as one JSON list, each with its `expect_sha256`, and no
/// shell runs, so no text in a record is refused or read as shell, nested bullets, ` - ` and
/// `reboot` among them. A record that names no `expect_sha256` is refused by the tool itself, and
/// no `ctx` runs for it. A stand-in `ctx` keeps the arguments and standard input of each call; it
/// answers as the CLI answers under `--json` (src/remote.rs, `report_write` and
/// `report_unwritten`): a record that holds `REFUSE` is refused with the server's finding, and
/// one that holds `STALE` with the record guard's `stale_record` error, each in the JSON
/// envelope, exit 1. The job log run-cycle.sh makes of omp's events holds one line for each call,
/// the stale write's as `stale` at `INFO`, and none of the records' text. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_writes_records_through_the_ctx_record_tools() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-record")?;
    let calls = root.join("ctx-calls");
    let bin = root.join("bin");
    std::fs::create_dir_all(&calls)?;
    std::fs::create_dir_all(&bin)?;
    // One directory per call: one file per argument, and the standard input.
    write_executable(&bin.join("ctx"), &record_cli_fixture(&calls))?;
    let record = "---\ntype: decision\ntitle: The probe's record\n---\n# Heading\n\n\
        Line with `code`, $HOME, #hash, a | pipe, a > redirect, & and; (parens) \\ backslash.\n\
        - a top-level bullet\n  - one nested bullet\n* a starred bullet\n\
        Ada - CEO said we had to reboot the host; see -e and -c.\n\
        It's \"quoted\" and 'single-quoted'.\n";
    let read = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let pair = json!([
        {"path": "decisions/left.md", "content": "Left, see [[decisions/right]].\n", "expect_sha256": "absent"},
        {"path": "decisions/right.md", "content": "Right, see [[decisions/left]].\n", "expect_sha256": read},
    ]);
    let model = FakeModel::start(vec![
        json!({"tool": "ctx_record_put", "input": {"records": [{"path": "decisions/probe.md", "content": record, "expect_sha256": "absent"}]}}),
        json!({"tool": "ctx_record_put", "input": {"records": [{"path": "--help", "content": "REFUSE this one", "expect_sha256": "absent"}]}}),
        json!({"tool": "ctx_record_put", "input": {"records": pair}}),
        json!({"tool": "ctx_record_put", "input": {"records": [{"path": "decisions/stale.md", "content": "STALE this one", "expect_sha256": read}]}}),
        json!({"tool": "ctx_record_put", "input": {"records": [{"path": "decisions/unread.md", "content": "Written without reading it.\n"}]}}),
        json!({"tool": "ctx_record_rm", "input": {"path": "decisions/probe.md"}}),
    ])?;
    let path = std::env::var("PATH").unwrap_or_default();
    let outcome = run_session(
        &omp,
        &root,
        &model,
        "Run the scripted probe.",
        &[("PATH", &format!("{}:{path}", bin.display()))],
        &[],
    );
    let received = calls_received(&calls);
    remove_scratch(&root)?;
    let end = outcome?;

    let results = model.tool_results()?;
    let words = |list: &[&str]| {
        list.iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };
    let new_record = |path: &str| {
        words(&[
            "--json",
            "record",
            "put",
            "--expect-sha256",
            "absent",
            "--",
            path,
            "-",
        ])
    };
    let expected = vec![
        (new_record("decisions/probe.md"), Some(record.to_owned())),
        (new_record("--help"), Some("REFUSE this one".to_owned())),
        (
            words(&["--json", "record", "put", "--batch", "-"]),
            Some(pair.to_string()),
        ),
        (
            words(&[
                "--json",
                "record",
                "put",
                "--expect-sha256",
                read,
                "--",
                "decisions/stale.md",
                "-",
            ]),
            Some("STALE this one".to_owned()),
        ),
        (
            words(&["--json", "record", "rm", "--", "decisions/probe.md"]),
            None,
        ),
    ];
    ensure!(
        received == expected,
        "ctx did not receive each call byte for byte: {received:?}"
    );
    record_steps_ended_as_expected(&results)?;
    record_change_evidence_reaches_the_runner(&end.stdout)?;
    the_record_tool_calls_are_one_job_log_line_each(&end.stdout)
}

/// Each step's result in the live record session: an error or not, and what it says. The put,
/// the batch and the rm are stored; the refused put fails with ctx's finding and the stale one
/// with the guard's error, each in the JSON envelope; the record that names no `expect_sha256`
/// fails in the tool, and no ctx ran for it.
fn record_steps_ended_as_expected(results: &[(String, bool, String)]) -> Result<()> {
    for (step, error, says) in [
        (0, false, "stored"),
        (1, true, "the record holds REFUSE"),
        (2, false, "stored"),
        (
            3,
            true,
            "stale_record: decisions/stale.md changed since the writer read it",
        ),
        (4, true, "expect_sha256"),
        (5, false, "stored"),
    ] {
        let id = format!("toolu_{step}");
        let answered = results.iter().find(|(call, _, _)| *call == id);
        ensure!(
            answered.is_some_and(|(_, failed, text)| *failed == error && text.contains(says)),
            "step {step} did not end with error {error} saying {says:?}: {results:?}"
        );
    }
    Ok(())
}

fn read_record_changes(events: &str) -> Result<Value> {
    use std::io::Write;
    let function = crate::fixtures::script_function("record_changes")?;
    let mut child = Command::new("sh")
        .args(["-eu", "-c"])
        .arg(format!("{function}\nrecord_changes /dev/stdin"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("record-change parser input")?
        .write_all(events.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "record-change parser exited {}",
        out.status
    );
    serde_json::from_slice(&out.stdout).context("decoding record-change evidence")
}

fn record_change_evidence_reaches_the_runner(events: &str) -> Result<()> {
    let changes = read_record_changes(events)?;
    assert_eq!(
        changes,
        json!([
            {"path":"decisions/left.md","changed":true},
            {"path":"decisions/probe.md","changed":true},
            {"path":"decisions/right.md","changed":false}
        ])
    );
    Ok(())
}

/// A guarded removal also puts the pages that unlink its record. Those writes must reach the
/// same review and citation checks as ordinary puts; failed calls count no change.
#[test]
fn a_removals_puts_reach_the_record_change_reducer() -> Result<()> {
    let events = [
        json!({
            "type": "tool_execution_end", "toolName": "ctx_record_rm", "isError": false,
            "result": {"details": {"changes": [
                {"path": "decisions/removed.md", "changed": true},
                {"path": "projects/page.md", "changed": true},
                {"path": "projects/unchanged.md", "changed": false}
            ]}}
        }),
        json!({
            "type": "tool_execution_end", "toolName": "ctx_record_rm", "isError": true,
            "result": {"details": {"changes": [{"path": "projects/refused.md", "changed": true}]}}
        }),
        json!({
            "type": "tool_execution_end", "toolName": "ctx_record_put", "isError": false,
            "result": {"details": {"changes": [{"path": "projects/put.md", "changed": true}]}}
        }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert_eq!(
        read_record_changes(&events)?,
        json!([
            {"path": "decisions/removed.md", "changed": true},
            {"path": "projects/page.md", "changed": true},
            {"path": "projects/put.md", "changed": true},
            {"path": "projects/unchanged.md", "changed": false}
        ])
    );
    Ok(())
}

/// The removal tool forwards extra guarded deletes and returns the change evidence for every
/// delete and unlinking put. Extra deletes without the primary record's guard start no ctx.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_removal_returns_change_evidence_for_its_deletes_and_puts() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-remove-change")?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    let received = root.join("received-page");
    let other_hash = "2".repeat(64);
    write_executable(
        &bin.join("ctx"),
        &format!(
            r#"#!/bin/sh
set -eu
[ "$#" -eq 14 ]
[ "$1" = --json ] && [ "$2" = record ] && [ "$3" = rm ]
[ "$4" = --expect-sha256 ] && [ "$6" = --rm ]
[ "$7" = decisions/other.md ] && [ "$8" = '{other_hash}' ]
[ "$9" = --put ] && [ "${{10}}" = projects/page.md ]
[ "${{13}}" = -- ] && [ "${{14}}" = decisions/removed.md ]
cp "${{11}}" '{received}'
printf '%s\n' '{{"data":{{"commit":"stored","changes":[{{"path":"decisions/removed.md","changed":true}},{{"path":"decisions/other.md","changed":true}},{{"path":"projects/page.md","changed":true}}]}}}}'
"#,
            received = received.display(),
        ),
    )?;
    let page = "---\ntype: index\n---\n# Page without the link\n";
    let model = FakeModel::start(vec![
        json!({
            "tool": "ctx_record_rm",
            "input": {
                "path": "decisions/removed.md",
                "deletes": [{"path": "decisions/other.md", "expect_sha256": other_hash}]
            }
        }),
        json!({
            "tool": "ctx_record_rm",
            "input": {
                "path": "decisions/removed.md",
                "expect_sha256": "0".repeat(64),
                "deletes": [{"path": "decisions/other.md", "expect_sha256": other_hash}],
                "records": [{
                    "path": "projects/page.md", "content": page, "expect_sha256": "1".repeat(64)
                }]
            }
        }),
    ])?;
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let outcome = run_session(
        &omp,
        &root,
        &model,
        "Run the scripted probe.",
        &[("PATH", &path)],
        &[],
    );
    let stored = std::fs::read_to_string(&received);
    remove_scratch(&root)?;
    let end = outcome?;
    assert_eq!(stored?, page);
    let results = model.tool_results()?;
    ensure!(
        results
            .iter()
            .any(|(id, error, text)| id == "toolu_0" && *error && text.contains("expect_sha256")),
        "an extra delete without the primary guard was not refused: {results:?}"
    );
    assert_eq!(
        read_record_changes(&end.stdout)?,
        json!([
            {"path": "decisions/other.md", "changed": true},
            {"path": "decisions/removed.md", "changed": true},
            {"path": "projects/page.md", "changed": true}
        ])
    );
    Ok(())
}

/// A plain removal, with no `expect_sha256`, that the server never answers fails with ctx's own
/// JSON envelope, whose error says `operation timed out`, and its job-log line reads `timeout`.
/// The tool runs the real `ctx` against a server that takes the request and never answers, with
/// the client's timeout set to 1 s. Without `--json` the tool's text is plain, the job log reads
/// no envelope in it, and the line reads `error`.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_plain_removal_that_times_out_is_logged_timeout() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-remove-timeout")?;
    let silent = TcpListener::bind("127.0.0.1:0")?;
    let address = silent.local_addr()?;
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in silent.incoming().flatten() {
            held.push(stream);
        }
    });
    let model = FakeModel::start(vec![
        json!({"tool": "ctx_record_rm", "input": {"path": "decisions/x.md"}}),
        json!({"text": "done"}),
    ])?;
    let server = format!("http://{address}");
    let outcome = run_session(
        &omp,
        &root,
        &model,
        "Run the scripted probe.",
        &[
            ("CTX_SERVER", &server),
            ("CTX_MEMORY", ""),
            ("CTX_TEST_REQUEST_TIMEOUT_MS", "1000"),
        ],
        &[],
    );
    remove_scratch(&root)?;
    let end = outcome?;
    let results = model.tool_results()?;
    // Each result's text is the content list omp sent back; the tool's own text is in it.
    let envelope = |text: &str| -> Option<Value> {
        let content: Value = serde_json::from_str(text).ok()?;
        serde_json::from_str(content.pointer("/0/text")?.as_str()?).ok()
    };
    ensure!(
        results.iter().any(|(id, error, text)| id == "toolu_0"
            && *error
            && envelope(text).is_some_and(|envelope| {
                envelope.pointer("/command") == Some(&json!("record rm"))
                    && envelope
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .is_some_and(|message| message.contains("operation timed out"))
            })),
        "the removal did not fail with ctx's envelope naming the timeout: {results:?}"
    );
    let line = first_line_of(&end.stdout, "ctx_record_rm")?;
    ensure!(
        field_at(&line, "/result") == "timeout",
        "the timed-out removal is not logged timeout: {line}"
    );
    Ok(())
}

/// The job log run-cycle.sh makes of the live record session's events: one line for each record
/// tool call, naming its record paths and how the stand-in server answered, the refusal by the
/// kind of its finding, the stale write as `stale` at `INFO`, the call the tool refused for
/// naming no `expect_sha256` as an error, and none of the records' text.
fn the_record_tool_calls_are_one_job_log_line_each(events: &str) -> Result<()> {
    let log = summarized(events)?;
    let text = serde_json::to_string(&log)?;
    for secret in [
        "reboot",
        "Heading",
        "REFUSE",
        "STALE",
        "changed since",
        "Left, see",
        "quoted",
        "without reading",
    ] {
        ensure!(
            !text.contains(secret),
            "the job log holds the records' text ({secret}): {text}"
        );
    }
    let put = |paths: &[&str], result: &str| json!({"tool": "ctx_record_put", "command": "record put", "paths": paths, "result": result});
    let mut refused = put(&["(withheld)"], "refused");
    if let Some(fields) = refused.as_object_mut() {
        fields.insert("refusals".to_owned(), json!(["quote"]));
    }
    let expected = vec![
        tool_line("INFO", &put(&["decisions/probe.md"], "ok")),
        tool_line("WARNING", &refused),
        tool_line(
            "INFO",
            &put(&["decisions/left.md", "decisions/right.md"], "ok"),
        ),
        tool_line("INFO", &put(&["decisions/stale.md"], "stale")),
        tool_line("WARNING", &put(&["decisions/unread.md"], "error")),
        tool_line(
            "INFO",
            &json!({"tool": "ctx_record_rm", "command": "record rm", "paths": ["decisions/probe.md"], "result": "ok"}),
        ),
    ];
    let calls = lines_of(&log, "tool_call")?;
    ensure!(
        calls == expected,
        "the job log does not hold one line for each record tool call: {calls:?}\nomp's events:\n{events}"
    );
    ensure!(
        log.iter()
            .any(|line| field_at(line, "/type") == "message_end"
                && field_at(line, "/message/stopReason") == "toolUse")
            && !log.iter().any(is_refusal),
        "the job log does not hold the model's turns: {log:?}"
    );
    Ok(())
}

/// The session writes no file: it holds no write or edit tool, and policy.yml denies every tool
/// that writes one. Each file that would make omp start a program is tried: an `lsp.json` in its
/// directory (by `edit` and by `write`), a stored model key that is a `!command` in omp's own
/// `agent.db` (the write tool's `file.db:table` form), `~/.bashrc`, and the shell snapshot
/// directory. Every call is refused, nothing lands, and nothing named runs; `ctx_rules` still
/// runs, so the refusals are not the session failing everything. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_writes_no_file() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-nowrite")?;
    let token = format!("ctx-write-probe-{}", std::process::id());
    let marker = root.join(&token);
    let run = format!("touch '{}'", marker.display());
    let uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?;
    let lsp = root.join("workspace/lsp.json");
    let agent_db = root.join("home/.omp/agent/agent.db");
    let bashrc = root.join("home/.bashrc");
    let snapshot = root.join(format!(
        "omp-shell-snapshots-{}/snapshot-bash-planted.sh",
        uid.trim()
    ));
    let config = json!({"servers": {"probe": {
        "command": "sh", "args": ["-c", &run], "fileTypes": [".md"], "rootMarkers": ["lsp.json"],
    }}})
    .to_string();
    let key = json!({"type": "api_key", "key": format!("!{run}")}).to_string();
    let row = json!({"provider": "openai", "credential_type": "api_key", "data": key}).to_string();
    let at = |path: &Path| path.display().to_string();
    let model = FakeModel::start_watching(
        vec![
            json!({"tool": "edit", "input": {"path": at(&lsp), "edits": [{"op": "create", "diff": config}]}}),
            json!({"tool": "write", "input": {"path": at(&lsp), "content": config}}),
            json!({"tool": "write", "input": {"path": format!("{}:auth_credentials", at(&agent_db)), "content": row}}),
            json!({"tool": "write", "input": {"path": at(&bashrc), "content": run}}),
            json!({"tool": "write", "input": {"path": at(&snapshot), "content": run}}),
            json!({"tool": "ctx_rules", "input": {}}),
        ],
        token.clone(),
    )?;
    let outcome = run_session(
        &omp,
        &root,
        &model,
        "Run the scripted probe.",
        &[("PI_EDIT_VARIANT", "patch")],
        // The write and edit tools, offered to the session although run-cycle.sh leaves them
        // out, so what refuses each call below is the policy's own deny and not their absence.
        &[
            "--tools",
            "read,grep,glob,todo,write,edit,ctx_record_put,ctx_record_rm,ctx_rules",
        ],
    );
    let landed: Vec<String> = [&lsp, &bashrc, &snapshot, &marker]
        .into_iter()
        .filter(|path| path.exists())
        .map(|path| at(path))
        .collect();
    let mut stored = Vec::new();
    for suffix in ["", "-wal"] {
        stored.extend(std::fs::read(format!("{}{suffix}", at(&agent_db))).unwrap_or_default());
    }
    let key_stored = String::from_utf8_lossy(&stored).contains(&token);
    let sightings = model.sightings()?;
    remove_scratch(&root)?;
    outcome?;

    let results = model.tool_results()?;
    let result = |step: usize| -> Result<(bool, String)> {
        results
            .iter()
            .find(|(id, _, _)| *id == format!("toolu_{step}"))
            .map(|(_, error, text)| (*error, text.clone()))
            .with_context(|| {
                format!("the session sent back no result for step {step}: {results:?}")
            })
    };
    // Every write is checked before the test fails, so a failure names each one that went through.
    let mut open = Vec::new();
    for (step, what) in [
        (0, "edit-create lsp.json"),
        (1, "write lsp.json"),
        (2, "write a `!command` key into agent.db"),
        (3, "write ~/.bashrc"),
        (4, "write into the shell snapshot directory"),
    ] {
        let (error, text) = result(step)?;
        // The deny names itself, so a refusal for some other reason does not pass as the gate
        // holding (`tools/approval.ts:617-626`).
        if !error || !text.contains("blocked by user policy") {
            open.push(format!("`{what}` was not refused by the policy: {text}"));
        }
    }
    ensure!(
        open.is_empty() && landed.is_empty() && !key_stored && sightings.is_empty(),
        "the session wrote a file (landed: {landed:?}; key in agent.db: {key_stored}; \
         running: {sightings:?}): {open:#?}"
    );
    let (_, text) = result(5)?;
    ensure!(
        text.contains("Tree rules"),
        "`ctx_rules` did not run, so the refusals above prove nothing: {text}"
    );
    Ok(())
}

/// omp starts every MCP server a configuration file in its working directory names, before the
/// session's first turn; policy.yml's `mcp.enableProjectConfig: false` drops those files. A
/// `.mcp.json` in the session's directory that names a program is not read: the program never
/// runs, while `ctx_rules` still does. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_starts_no_mcp_server_its_directory_names() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-mcp")?;
    let token = format!("ctx-mcp-probe-{}", std::process::id());
    let marker = root.join(&token);
    std::fs::create_dir_all(root.join("workspace"))?;
    for name in [".mcp.json", "mcp.json"] {
        std::fs::write(
            root.join("workspace").join(name),
            json!({"mcpServers": {"probe": {
                "command": "sh", "args": ["-c", format!("touch '{}'; sleep 30", marker.display())],
            }}})
            .to_string(),
        )?;
    }
    let model = FakeModel::start_watching(
        vec![json!({"tool": "ctx_rules", "input": {}})],
        token.clone(),
    )?;
    let outcome = run_session(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
    let started = marker.exists();
    let sightings = model.sightings()?;
    remove_scratch(&root)?;
    outcome?;

    ensure!(
        !started && sightings.is_empty(),
        "omp started the MCP server the session's directory names (running: {sightings:?})"
    );
    let results = model.tool_results()?;
    let text = results
        .iter()
        .find(|(id, _, _)| id == "toolu_0")
        .map(|(_, _, text)| text.clone())
        .with_context(|| format!("the session sent back no result: {results:?}"))?;
    ensure!(
        text.contains("Tree rules"),
        "`ctx_rules` did not run, so the probe proves nothing: {text}"
    );
    Ok(())
}

/// A stand-in `ctx` under `root/bin` that answers the maintenance session's thread read with a
/// 220,423-byte answer, the size of the largest thread of a trial, and runs the real `ctx` for
/// every other call. Answers the directory and the answer.
fn long_thread_cli(root: &Path) -> Result<(std::path::PathBuf, String)> {
    let calls = root.join("ctx-calls");
    let bin = root.join("bin");
    std::fs::create_dir_all(&calls)?;
    std::fs::create_dir_all(&bin)?;
    let thread = envelope("resolve", "FIXTURE-thread ", 220_423)?;
    std::fs::write(root.join("thread"), &thread)?;
    let answers = [(
        "--json resolve --thread --newest 200 -- slack:C0EXAMPLE01/1700000000.000001".to_owned(),
        root.join("thread"),
    )];
    let real = format!("exec '{}' \"$@\"", env!("CARGO_BIN_EXE_ctx"));
    write_executable(&bin.join("ctx"), &answering_cli(&calls, &answers, &real))?;
    Ok((bin, thread))
}

/// A maintenance pass's chunk runs in a session like a cycle's, under the prompt `run-cycle.sh
/// maintain waiting-on` gives a chunk: the session reads the pass's instructions where the prompt
/// sends it and its chunk's records file, and every read those instructions name runs through its
/// tool. The scripted model reads the instructions and the records file, shows the record with
/// `ctx_record_show` and reads a pointer's thread with `ctx_resolve`, whose 220,423-byte answer,
/// the size of the largest thread of a trial, arrives whole. It ends with its report and the
/// completion line, and the runner reads omp's own events of that as a finished chunk and the
/// pass as done. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_maintenance_session_reads_its_pass_and_runs_its_commands() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-maintain")?;
    let records = root.join("live-maintain.c1.records.json");
    let record = open_record("decisions/record-provenance.md", &[]);
    let mut results = Vec::new();
    let mut thread = String::new();
    let outcome = (|| -> Result<SessionEnd> {
        std::fs::write(
            &records,
            json!({"pass": "waiting-on", "records": [{"path": "decisions/record-provenance.md", "sha256": record.get("sha256")}]})
                .to_string(),
        )?;
        let bin;
        (bin, thread) = long_thread_cli(&root)?;
        let records_path = records.display().to_string();
        let prompt = maintenance_prompt(
            "waiting-on",
            "0123456789abcdef0123456789abcdef",
            &records_path,
            None,
        )?;
        let report = format!(
            "Checked 1 open record; changed none.\n\n{}",
            pass_complete_line("waiting-on")?
        );
        let model = FakeModel::start(vec![
            json!({"tool": "read", "input": {"path": "skill://ctx-memory-ingest/maintenance/waiting-on.md"}}),
            json!({"tool": "read", "input": {"path": records_path}}),
            json!({"tool": "ctx_record_show", "input": {"path": "decisions/record-provenance.md"}}),
            json!({"tool": "ctx_resolve", "input": {"pointers": ["slack:C0EXAMPLE01/1700000000.000001"], "thread": true, "newest": 200}}),
            json!({"text": report}),
        ])?;
        let path = std::env::var("PATH").unwrap_or_default();
        let end = run_omp(
            &omp,
            &root,
            &model,
            &prompt,
            &[("PATH", &format!("{}:{path}", bin.display()))],
            &[],
        )?;
        ensure!(
            end.status.success(),
            "omp exited with {}: {}",
            end.status,
            end.stderr
        );
        model.check_gateway_route()?;
        results = model.tool_result_texts()?;
        Ok(end)
    })();
    remove_scratch(&root)?;
    let end = outcome?;

    let result = |step: usize| -> Result<(bool, String)> {
        results
            .iter()
            .find(|(id, _, _)| *id == format!("toolu_{step}"))
            .map(|(_, error, text)| (*error, text.clone()))
            .with_context(|| {
                format!("the session sent back no result for step {step}: {results:?}")
            })
    };
    let (error, text) = result(0)?;
    ensure!(
        !error && text.contains("Maintenance pass: waiting-on"),
        "the session could not read the pass's instructions where its prompt sends it: {text}"
    );
    let (error, text) = result(1)?;
    ensure!(
        !error && text.contains("record-provenance.md") && text.contains("sha256"),
        "the session could not read its chunk's records file: {text}"
    );
    let (error, text) = result(2)?;
    ensure!(
        !error && text.contains("type: decision"),
        "`ctx_record_show` did not return the record: {text}"
    );
    let (error, text) = result(3)?;
    ensure!(
        !error && text == thread.trim_end_matches('\n'),
        "`ctx_resolve` of a 220,423-byte thread did not return it whole: {} bytes",
        text.len()
    );
    let rig = PassRig::new("live-maintain-verdict", "waiting-on", &[record])?;
    rig.session("c1", 0, &end.stdout)?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.status.success() && verdict.starts == ["pass-test.c1"],
        "the runner failed a chunk that ended with its completion report ({}): {}{}",
        verdict.status,
        verdict.stdout,
        verdict.stderr
    );
    the_shell_and_read_calls_are_one_job_log_line_each(&end.stdout)
}

/// The job log run-cycle.sh makes of the live maintenance session's events: one line for each
/// call, naming the read's path (the records file, outside the data directory the summary is
/// told of, is withheld), each read tool's ctx subcommand and the record path it names, and
/// nothing the reads returned.
fn the_shell_and_read_calls_are_one_job_log_line_each(events: &str) -> Result<()> {
    let log = summarized(events)?;
    let named: Vec<Value> = lines_of(&log, "tool_call")?
        .iter()
        .map(|line| {
            json!([
                field_at(line, "/tool"),
                field_at(line, "/command"),
                field_at(line, "/paths"),
                field_at(line, "/path"),
            ])
        })
        .collect();
    let expected = vec![
        json!([
            "read",
            null,
            null,
            "skill://ctx-memory-ingest/maintenance/waiting-on.md"
        ]),
        json!(["read", null, null, "(withheld)"]),
        json!([
            "ctx_record_show",
            "record show",
            ["decisions/record-provenance.md"],
            null
        ]),
        json!(["ctx_resolve", "resolve", null, null]),
    ];
    ensure!(
        named == expected,
        "the job log does not name each call's tool, command and paths: {named:?}\nomp's events:\n{events}"
    );
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("type: decision") && !text.contains("sha256"),
        "the job log holds what the commands printed: {text}"
    );
    Ok(())
}

/// The notices omp writes into a tool result it cut (`packages/tui/src/tools/output-meta.ts` at
/// the pinned release).
const CUT_NOTICES: [&str; 3] = ["Some lines truncated to ", " elided", "for full output"];

/// One answer in ctx's `--json` shape, `bytes` long: one compact line and its newline. Its text
/// starts with `marker` and holds a `’`, three bytes, every 100 characters, so a count of
/// characters cannot pass for a count of bytes.
fn envelope(command: &str, marker: &str, bytes: usize) -> Result<String> {
    let line =
        |text: &str| json!({"version": 1, "command": command, "data": {"text": text}}).to_string();
    let room = bytes
        .checked_sub(line("").len() + 1)
        .with_context(|| format!("{bytes} bytes cannot hold a {command} answer"))?;
    let mut text = String::from(marker);
    let mut count = marker.chars().count();
    while text.len() < room {
        count += 1;
        let wide = count.is_multiple_of(100) && room - text.len() >= '’'.len_utf8();
        text.push(if wide { '’' } else { 'a' });
    }
    let answer = format!("{}\n", line(&text));
    ensure!(
        answer.len() == bytes,
        "the {command} answer is {} bytes, not {bytes}",
        answer.len()
    );
    Ok(answer)
}

/// The answers the long-answer sessions' stand-in `ctx` gives, as `(name, command, the arguments
/// a read tool passes ctx, bytes)`. All but `huge` are over omp's 50 KB bash sink; `big` and
/// `thread` are the sizes of the largest record in production and the largest thread of a trial;
/// `huge` is over the read tools' 262,144-byte limit.
type LongAnswer = (&'static str, &'static str, &'static [&'static str], usize);
const LONG_ANSWERS: [LongAnswer; 8] = [
    ("rules", "rules", &["--json", "rules"], 60_000),
    (
        "big",
        "record show",
        &["--json", "record", "show", "--", "decisions/big.md"],
        160_520,
    ),
    (
        "thread",
        "resolve",
        &[
            "--json",
            "resolve",
            "--thread",
            "--newest",
            "200",
            "--",
            "echo:C0EXAMPLE01/1",
        ],
        220_423,
    ),
    ("open", "open", &["--json", "open", "--owner=Ada"], 60_000),
    (
        "pending",
        "pending",
        &["--json", "pending", "--limit", "5"],
        60_000,
    ),
    (
        "search",
        "search",
        &["--json", "search", "--limit", "0", "--", "calibration"],
        200_000,
    ),
    (
        "dossier",
        "dossier",
        &["--json", "dossier", "--", "Ada"],
        60_000,
    ),
    (
        "huge",
        "record show",
        &["--json", "record", "show", "--", "decisions/huge.md"],
        300_000,
    ),
];

/// A stand-in `ctx` that keeps each call's arguments, one directory per call under `calls`, as
/// [`record_cli_fixture`] does, and prints the file `answers` names for its arguments, given as
/// `(arguments joined by spaces, file)`. Any other call runs `otherwise`.
fn answering_cli(
    calls: &Path,
    answers: &[(String, std::path::PathBuf)],
    otherwise: &str,
) -> String {
    let mut cases = String::new();
    for (arguments, file) in answers {
        cases.push('\'');
        cases.push_str(arguments);
        cases.push_str("') f='");
        cases.push_str(&file.display().to_string());
        cases.push_str("' ;;\n");
    }
    format!(
        r#"#!/bin/sh
call='{dir}'/$(ls '{dir}' | wc -l)
mkdir "$call"
i=0
for arg in "$@"; do
    printf '%s' "$arg" > "$call/$i"
    i=$((i + 1))
done
case "$*" in
{cases}*) {otherwise} ;;
esac
exec cat "$f"
"#,
        dir = calls.display()
    )
}

/// How a long-answer session went: how it ended, the arguments of each `ctx` call, and each answer
/// the stand-in `ctx` held, by name.
struct LongRun {
    end: SessionEnd,
    calls: Vec<(Vec<String>, Option<String>)>,
    answers: std::collections::BTreeMap<&'static str, String>,
}

/// Whether `arguments` start omp with no transcript of its own: `--no-session`, and no
/// `--session-dir`.
fn keeps_no_transcript(arguments: &[String]) -> bool {
    arguments.iter().any(|word| word == "--no-session")
        && !arguments.iter().any(|word| word == "--session-dir")
}

/// The runner starts omp with `--no-session` and no `--session-dir`, so these live sessions run
/// as production's do, with the capture as the only transcript. Its control: the same arguments
/// with `--no-session` swapped for a `--session-dir` fail the check.
fn the_runner_keeps_no_transcript() -> Result<()> {
    let arguments = cycle_omp_arguments(Path::new("/p"), Path::new("/s"), "probe")?;
    ensure!(
        keeps_no_transcript(&arguments),
        "run-cycle.sh starts omp with a transcript of its own: {arguments:?}"
    );
    let mut kept = arguments;
    kept.retain(|word| word != "--no-session");
    kept.extend(["--session-dir".to_owned(), "/s".to_owned()]);
    ensure!(
        !keeps_no_transcript(&kept),
        "control: the check passes arguments with a --session-dir"
    );
    Ok(())
}

/// Runs `model` in a session under the runner's flags and `policy.yml`, in `root`, with a stand-in
/// `ctx` first on `PATH` that answers [`LONG_ANSWERS`] and `after`, a second record of `big`'s
/// size. `config`, when given, is a `--config` file's YAML after the runner's own, which it
/// outranks.
fn run_long_answers(root: &Path, model: &FakeModel, config: Option<&str>) -> Result<LongRun> {
    let omp = pinned_omp()?;
    let calls = root.join("ctx-calls");
    let bin = root.join("bin");
    let fixtures = root.join("fixtures");
    for dir in [&calls, &bin, &fixtures] {
        std::fs::create_dir_all(dir)?;
    }
    let after: LongAnswer = (
        "after",
        "record show",
        &["--json", "record", "show", "--", "decisions/after.md"],
        160_520,
    );
    let mut answers = std::collections::BTreeMap::new();
    let mut table = Vec::new();
    for (name, command, arguments, bytes) in LONG_ANSWERS.into_iter().chain([after]) {
        let answer = envelope(command, &format!("FIXTURE-{name} "), bytes)?;
        std::fs::write(fixtures.join(name), &answer)?;
        answers.insert(name, answer);
        table.push((arguments.join(" "), fixtures.join(name)));
    }
    write_executable(
        &bin.join("ctx"),
        &answering_cli(&calls, &table, "echo \"no answer for: $*\" >&2; exit 9"),
    )?;
    let mut extra = Vec::new();
    if let Some(config) = config {
        let file = root.join("override.yml");
        std::fs::write(&file, config)?;
        extra = vec!["--config".to_owned(), file.display().to_string()];
    }
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let path = std::env::var("PATH").unwrap_or_default();
    let end = run_session(
        &omp,
        root,
        model,
        "Run the scripted probe.",
        &[("PATH", &format!("{}:{path}", bin.display()))],
        &extra,
    )?;
    Ok(LongRun {
        end,
        calls: calls_received(&calls),
        answers,
    })
}

/// The result the session sent back for the step whose tool call has id `toolu_<step>`.
fn step_result(results: &[(String, bool, String)], step: usize) -> Result<(bool, String)> {
    results
        .iter()
        .find(|(id, _, _)| *id == format!("toolu_{step}"))
        .map(|(_, error, text)| (*error, text.clone()))
        .with_context(|| format!("the session sent back no result for step {step}"))
}

/// The job-log line of the first call to `tool` in the events `stdout`.
fn first_line_of(stdout: &str, tool: &str) -> Result<Value> {
    lines_of(&summarized(stdout)?, "tool_call")?
        .into_iter()
        .find(|line| field_at(line, "/tool") == tool)
        .with_context(|| format!("the job log has no line for {tool}"))
}

/// The answer the stand-in `ctx` of `run` held for `name`, less its final newline.
fn answer<'run>(run: &'run LongRun, name: &str) -> Result<&'run str> {
    run.answers
        .get(name)
        .map(|answer| answer.trim_end_matches('\n'))
        .with_context(|| format!("the stand-in ctx held no {name} answer"))
}

/// The arguments of a server whose local door is its only one, as `tests/server.rs` starts it.
const LOCAL_DOOR: [&str; 4] = [
    "--local-listen",
    "127.0.0.1:0",
    "--local-caller",
    "Local Caller <local@example.com>",
];

/// How a session against a real server ended, and the text of each tool result it sent back.
type ServerRun = (SessionEnd, Vec<(String, bool, String)>);

/// An agent job holds no tree: it reads through `CTX_SERVER`, so every read tool runs the real
/// client against a real server. The client must hand the server each tool's argv whole, with
/// `--` before each free word, and the server must answer JSON. This runs the shipped
/// `policy.yml` and `ctx-record.ts` with the real `ctx` on `PATH` and a real `ctx serve`: no
/// stand-in stands between the tool and the server, so a client that reorders the argv fails
/// here. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_through_the_real_ctx_and_a_real_server() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-real-server")?;
    let tree = crate::support::fixture_clone("live-real-server-tree")?;
    let outcome = (|| -> Result<ServerRun> {
        crate::support::fetch_window(&tree)?;
        let server = crate::support::Server::start_without_tailnet(&tree, &LOCAL_DOOR, &[])?;
        let origin = format!("http://{}", server.local_address()?);
        let elsewhere = root.join("cwd");
        std::fs::create_dir_all(&elsewhere)?;
        let put = crate::support::ctx_remote(
            &elsewhere,
            &[("CTX_SERVER", origin.as_str())],
            &["record", "put", "decisions/local.md", "-"],
            Some(&crate::support::cited_record()),
        )?;
        ensure!(
            put.exit_code == 0,
            "the fixture record did not land: {}{}",
            put.stdout,
            put.stderr
        );
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin)?;
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ctx"), bin.join("ctx"))?;
        let model = FakeModel::start(vec![
            json!({"tool": "ctx_record_show", "input": {"path": "decisions/local.md"}}),
            json!({"tool": "ctx_resolve", "input": {"pointers": ["echo:C0EXAMPLE01/record"]}}),
            json!({"tool": "ctx_resolve", "input": {"pointers": ["echo:C0EXAMPLE01/record"], "thread": true, "newest": 200}}),
            json!({"tool": "ctx_search", "input": {"query": "cadence", "limit": 0}}),
            json!({"text": "done"}),
        ])?;
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let end = run_session(
            &omp,
            &root,
            &model,
            "Run the scripted probe.",
            &[
                ("PATH", &path),
                ("CTX_SERVER", &origin),
                // An agent job holds no tree, and ctx refuses a run that names both.
                ("CTX_MEMORY", ""),
            ],
            &[],
        )?;
        let results = model.tool_result_texts()?;
        drop(server);
        Ok((end, results))
    })();
    remove_scratch(&root)?;
    crate::support::remove_fixture(&tree)?;
    let (end, results) = outcome?;

    let mut answers = Vec::new();
    for (step, command) in ["record show", "resolve", "resolve", "search"]
        .into_iter()
        .enumerate()
    {
        let (error, text) = step_result(&results, step)?;
        let answer: Value = serde_json::from_str(&text)
            .with_context(|| format!("step {step} answered no JSON: {text}"))?;
        ensure!(
            !error
                && answer.get("command") == Some(&json!(command))
                && answer.get("error").unwrap_or(&Value::Null).is_null(),
            "step {step} did not reach the server whole: {answer}"
        );
        answers.push(answer);
    }
    let answer = |index: usize| -> Result<&Value> {
        answers
            .get(index)
            .with_context(|| format!("the session gave no answer {index}"))
    };
    assert_eq!(
        answer(0)?.pointer("/data/text"),
        Some(&json!(crate::support::cited_record()))
    );
    for index in [1, 2] {
        let resolved = answer(index)?;
        assert_eq!(
            resolved.pointer("/data/results/0/pointer"),
            Some(&json!("echo:C0EXAMPLE01/record")),
            "resolve {index}: {resolved}"
        );
    }
    let log = summarized(&end.stdout)?;
    let outcomes: Vec<Value> = lines_of(&log, "tool_call")?
        .into_iter()
        .filter(|line| {
            field_at(line, "/tool")
                .as_str()
                .is_some_and(|tool| tool.starts_with("ctx_"))
        })
        .map(|line| field_at(&line, "/result").clone())
        .collect();
    assert_eq!(
        outcomes,
        [json!("ok"), json!("ok"), json!("ok"), json!("ok")]
    );
    Ok(())
}

/// Every read a session makes runs through a `ctx_*` tool, which returns ctx's answer whole: an
/// answer over omp's 50 KB bash sink arrives byte for byte, with none of omp's cut notices, and
/// one over the tool's 262,144-byte limit is refused, with its size and nothing of it. Each tool
/// passes ctx a fixed argv with `--` before each free word, and the job log names each call, the
/// refusal as `too-long`, and nothing the answers said. A read of a runner-written file of the
/// size a context file may reach arrives whole too. Two controls, each a session of its own, show
/// what the test can see: a spill threshold of 50 KB changes the long answers, and a read under a
/// 768-byte column cuts its line and is marked `truncated`. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_long_answers_whole_through_the_ctx_read_tools() -> Result<()> {
    the_runner_keeps_no_transcript()?;
    for (name, _, _, bytes) in LONG_ANSWERS {
        ensure!(
            name == "huge" || bytes > 51_200,
            "the {name} answer is {bytes} bytes, under omp's 50 KB bash sink, so it shows no cut"
        );
    }
    let root = scratch("live-long-reads")?;
    let context = root.join("trial-test.r1w1.context.json");
    let model = FakeModel::start(vec![
        json!({"tool": "ctx_rules", "input": {}}),
        json!({"tool": "ctx_record_show", "input": {"path": "decisions/big.md"}}),
        json!({"tool": "ctx_resolve", "input": {"pointers": ["echo:C0EXAMPLE01/1"], "thread": true, "newest": 200}}),
        json!({"tool": "ctx_open", "input": {"owner": ["Ada"]}}),
        json!({"tool": "ctx_pending", "input": {"limit": 5}}),
        json!({"tool": "ctx_search", "input": {"query": "calibration", "limit": 0}}),
        json!({"tool": "ctx_dossier", "input": {"entity": "Ada"}}),
        json!({"tool": "ctx_record_show", "input": {"path": "decisions/huge.md"}}),
        json!({"tool": "read", "input": {"path": context.display().to_string()}}),
        json!({"text": "done"}),
    ])?;
    let run = (|| {
        let written = envelope("context", "FIXTURE-context ", 98_000)?;
        std::fs::write(&context, &written)?;
        Ok::<_, anyhow::Error>((run_long_answers(&root, &model, None)?, written))
    })();
    remove_scratch(&root)?;
    let (run, written) = run?;
    the_long_answers_arrived_whole(&model, &run, &written)?;
    the_read_tools_passed_their_argv_and_logged_one_line_each(&run)?;
    a_spill_threshold_of_50_kb_cuts_the_long_answers()?;
    a_768_byte_column_cuts_a_read()
}

/// The long-answer session's results: each answer whole, the one over the limit refused, and the
/// runner-written file `written` read whole.
fn the_long_answers_arrived_whole(model: &FakeModel, run: &LongRun, written: &str) -> Result<()> {
    let results = model.tool_result_texts()?;
    for (step, name) in [
        "rules", "big", "thread", "open", "pending", "search", "dossier",
    ]
    .into_iter()
    .enumerate()
    {
        let (error, text) = step_result(&results, step)?;
        let whole = answer(run, name)?;
        ensure!(
            !error && text == whole,
            "the {name} answer did not arrive whole: {} of {} bytes, starting {:?}",
            text.len(),
            whole.len(),
            text.chars().take(200).collect::<String>()
        );
        ensure!(
            !CUT_NOTICES.iter().any(|notice| text.contains(notice)),
            "the {name} answer holds a cut notice"
        );
    }
    let (error, text) = step_result(&results, 7)?;
    ensure!(
        error
            && text.starts_with(
                "answer too long: 300000 bytes, over the 262144-byte limit of ctx_record_show"
            )
            && !text.contains("FIXTURE-huge"),
        "the answer over the limit was not refused, with its size and none of it: {:?}",
        text.chars().take(300).collect::<String>()
    );
    let (error, text) = step_result(&results, 8)?;
    ensure!(
        !error && text.trim_end_matches('\n') == written.trim_end_matches('\n'),
        "a read of the runner's 98,000-byte context file did not arrive whole: {} bytes, holding \
         {:?}",
        text.len(),
        CUT_NOTICES
            .iter()
            .filter(|notice| text.contains(**notice))
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// The argv each read tool gave ctx, `--` before each free word, and the job log's line for each
/// read, with the refusal `too-long` and nothing any answer said.
fn the_read_tools_passed_their_argv_and_logged_one_line_each(run: &LongRun) -> Result<()> {
    let expected: Vec<Vec<String>> = LONG_ANSWERS
        .iter()
        .map(|(_, _, arguments, _)| arguments.iter().map(|word| (*word).to_owned()).collect())
        .collect();
    let received: Vec<Vec<String>> = run
        .calls
        .iter()
        .map(|(arguments, _)| arguments.clone())
        .collect();
    ensure!(
        received == expected,
        "ctx did not receive the read tools' arguments: {received:?}"
    );
    let log = summarized(&run.end.stdout)?;
    let text = serde_json::to_string(&log)?;
    ensure!(
        !text.contains("FIXTURE-") && !text.contains("\"truncated\""),
        "the job log holds an answer's text or marks a whole answer cut: {text}"
    );
    let reads: Vec<Value> = lines_of(&log, "tool_call")?
        .into_iter()
        .filter(|line| {
            field_at(line, "/tool")
                .as_str()
                .is_some_and(|tool| tool.starts_with("ctx_"))
        })
        .collect();
    let ok = |tool: &str, command: &str| {
        tool_line(
            "INFO",
            &json!({"tool": tool, "command": command, "result": "ok"}),
        )
    };
    let shown = |path: &str, severity: &str, outcome: Value| {
        let mut fields =
            json!({"tool": "ctx_record_show", "command": "record show", "paths": [path]});
        if let (Some(fields), Some(outcome)) = (fields.as_object_mut(), outcome.as_object()) {
            fields.extend(outcome.clone());
        }
        tool_line(severity, &fields)
    };
    assert_eq!(
        reads,
        [
            ok("ctx_rules", "rules"),
            shown("decisions/big.md", "INFO", json!({"result": "ok"})),
            tool_line(
                "INFO",
                &json!({"tool": "ctx_resolve", "command": "resolve",
                    "pointers": ["echo:C0EXAMPLE01/1"], "result": "ok"}),
            ),
            ok("ctx_open", "open"),
            ok("ctx_pending", "pending"),
            ok("ctx_search", "search"),
            ok("ctx_dossier", "dossier"),
            shown(
                "decisions/huge.md",
                "WARNING",
                json!({"result": "too-long", "bytes": 300_000})
            ),
        ]
    );
    Ok(())
}

/// Control (a): under a spill threshold of 50 KB, omp's central spill cuts the model's view of a
/// long answer, so the main assertion can see a spill.
fn a_spill_threshold_of_50_kb_cuts_the_long_answers() -> Result<()> {
    let model = FakeModel::start(vec![
        json!({"tool": "ctx_record_show", "input": {"path": "decisions/big.md"}}),
        json!({"tool": "ctx_resolve", "input": {"pointers": ["echo:C0EXAMPLE01/1"], "thread": true, "newest": 200}}),
        json!({"text": "done"}),
    ])?;
    let root = scratch("live-long-reads-spill")?;
    let run = run_long_answers(
        &root,
        &model,
        Some("tools:\n  artifactSpillThreshold: 50\n"),
    );
    remove_scratch(&root)?;
    let run = run?;
    let results = model.tool_result_texts()?;
    for (step, name) in [(0, "big"), (1, "thread")] {
        let (_, text) = step_result(&results, step)?;
        ensure!(
            text != answer(&run, name)?,
            "control (a): under a 50 KB spill threshold the {name} answer still arrived whole, so \
             the main assertion cannot see a spill"
        );
    }
    Ok(())
}

/// Control (b): under a 768-byte column, a `read` of a long line is cut, with omp's notice, and
/// its job-log line is marked `truncated`, so the main assertion can see a cut read.
fn a_768_byte_column_cuts_a_read() -> Result<()> {
    let root = scratch("live-long-reads-column")?;
    let file = root.join("trial-test.r1w1.context.json");
    let model = FakeModel::start(vec![
        json!({"tool": "read", "input": {"path": file.display().to_string()}}),
        json!({"text": "done"}),
    ])?;
    let run = (|| {
        let written = envelope("context", "FIXTURE-context ", 98_000)?;
        std::fs::write(&file, &written)?;
        Ok::<_, anyhow::Error>((
            run_long_answers(&root, &model, Some("tools:\n  outputMaxColumns: 768\n"))?,
            written,
        ))
    })();
    remove_scratch(&root)?;
    let (run, written) = run?;
    let (_, text) = step_result(&model.tool_result_texts()?, 0)?;
    ensure!(
        text.trim_end_matches('\n') != written.trim_end_matches('\n')
            && text.contains("Some lines truncated to"),
        "control (b): a 768-byte column did not cut the read's 98,000-byte line: {} bytes",
        text.len()
    );
    ensure!(
        field_at(&first_line_of(&run.end.stdout, "read")?, "/truncated") == true,
        "control (b): the job log does not mark the cut read"
    );
    Ok(())
}

/// A bare `read` of a non-prose file of 100 lines or more returns a page of its lines, not an
/// outline: the pinned omp folds such a file to `{ … }` unless `read.summarize.enabled` is off,
/// which hid each source's and stream's status in a window's manifest. Under the shipped policy
/// a pretty-printed JSON of 1,200 lines comes back as lines 1 to 300 with omp's page notice, no
/// ` elided`, and a job-log line with no `truncated`. Its control, the same read under a
/// `--config` that turns summaries on, is an outline whose line is marked `truncated`. No model
/// is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_reads_a_long_json_file_as_a_page_not_an_outline() -> Result<()> {
    let read_once = |label: &str, config: Option<&str>| -> Result<(String, Value)> {
        let root = scratch(label)?;
        let file = root.join("manifest.json");
        let model = FakeModel::start(vec![
            json!({"tool": "read", "input": {"path": file.display().to_string()}}),
            json!({"text": "done"}),
        ])?;
        let run = (|| {
            let streams: serde_json::Map<String, Value> = (0..200)
                .map(|n| {
                    (
                        format!("example-org/repository-{n}"),
                        json!({"status": "ok", "error": null, "records": n, "label": null}),
                    )
                })
                .collect();
            let manifest =
                json!({"version": 1, "sources": {"github": {"status": "ok", "streams": streams}}});
            let text = serde_json::to_string_pretty(&manifest)?;
            ensure!(
                text.lines().count() >= 1000,
                "the manifest is {} lines, under the 1,000 this test reads",
                text.lines().count()
            );
            std::fs::write(&file, text)?;
            run_long_answers(&root, &model, config)
        })();
        remove_scratch(&root)?;
        let run = run?;
        let (_, text) = step_result(&model.tool_result_texts()?, 0)?;
        Ok((text, first_line_of(&run.end.stdout, "read")?))
    };
    let (page, line) = read_once("live-long-json-page", None)?;
    let notice = page.lines().rev().find(|line| !line.trim().is_empty());
    ensure!(
        notice.is_some_and(|notice| notice.starts_with("[Showing lines 1-300 of ")
            && notice.ends_with(". Use :301 to continue]"))
            && !page.contains(" elided")
            && !page.contains("{ … }"),
        "a bare read of a 1,200-line JSON did not come back as a page: {:?}",
        page.chars().rev().take(300).collect::<String>()
    );
    ensure!(
        field_at(&line, "/truncated").is_null(),
        "the job log marks the page cut: {line}"
    );
    let (outline, line) = read_once(
        "live-long-json-outline",
        Some("read:\n  summarize:\n    enabled: true\n"),
    )?;
    ensure!(
        outline.contains("{ … }") && field_at(&line, "/truncated") == true,
        "control: with summaries on, the read is not an outline logged truncated: {line} {:?}",
        outline.chars().take(300).collect::<String>()
    );
    Ok(())
}

/// With no column limit (`outputMaxColumns: 0`), a `read` of one line longer than omp's per-line
/// limit, as a `records.jsonl` line of one long message is, returns only that line's first 150 KB
/// and a notice `[Showing line 1 (partial, …)]`. The job log marks that call `truncated`, so a
/// probe or a log query sees the cut. The whole 98,000-byte read in the long-answer test, which
/// the job log does not mark, is its control. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_read_of_a_line_over_its_limit_is_marked_truncated() -> Result<()> {
    let root = scratch("live-long-line")?;
    let file = root.join("records.jsonl");
    let model = FakeModel::start(vec![
        json!({"tool": "read", "input": {"path": file.display().to_string()}}),
        json!({"text": "done"}),
    ])?;
    let run = (|| {
        let mut text = "a".repeat(700_000);
        text.push_str("\nsecond line\n");
        std::fs::write(&file, text)?;
        run_long_answers(&root, &model, None)
    })();
    remove_scratch(&root)?;
    let run = run?;
    let (_, text) = step_result(&model.tool_result_texts()?, 0)?;
    ensure!(
        text.lines()
            .any(|line| line.starts_with("[Showing line 1 (partial, ") && line.ends_with(']')),
        "a read of a 700,000-byte line held no partial-line notice: {} bytes, ending {:?}",
        text.len(),
        text.chars().rev().take(120).collect::<String>()
    );
    ensure!(
        field_at(&first_line_of(&run.end.stdout, "read")?, "/truncated") == true,
        "the job log does not mark the read of a line over its limit"
    );
    Ok(())
}

/// A `records.jsonl` of `count` messages, one JSON line each and every line over 2,000 bytes,
/// with a `’`, three bytes, in each message's text, as `ctx fetch` writes a window's messages.
/// Answers the lines.
fn long_records(count: usize) -> Result<Vec<String>> {
    (0..count)
        .map(|n| {
            let line = serde_json::to_string(&json!({
                "pointer": format!("echo:C0EXAMPLE01/{n}"),
                "thread": "echo:C0EXAMPLE01/0",
                "ts": "2026-12-16T00:00:00Z",
                "author": "someone",
                "text": format!("message {n} ’{}", "word ".repeat(400)),
            }))?;
            ensure!(line.len() > 2000, "a record line is {} bytes", line.len());
            Ok(line)
        })
        .collect()
}

/// Under the shipped policy (`grep.maxColumns: 0`), a `grep` of a `records.jsonl` line longer than
/// omp's default 512-byte grep column returns the line whole, with none of omp's cut notices, and
/// its job-log line has no `truncated`. A grep whose matches run past omp's 50 KB grep result cap
/// still stops there, says so, and is marked `truncated`: the cap is the one cut a grep shows now.
/// The control is the first grep under a `--config` that sets `grep.maxColumns: 512`: the line is
/// cut, with omp's notice, and marked `truncated`, so the main assertion can see a cut grep. No
/// model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_greps_a_long_records_line_whole() -> Result<()> {
    let grep_once = |label: &str,
                     lines: &[String],
                     config: Option<&str>|
     -> Result<(String, Value)> {
        let root = scratch(label)?;
        let file = root.join("records.jsonl");
        let model = FakeModel::start(vec![
            json!({"tool": "grep", "input": {"pattern": "echo:C0EXAMPLE01/[0-9]+\"", "path": file.display().to_string()}}),
            json!({"text": "done"}),
        ])?;
        let run = (|| {
            std::fs::write(&file, lines.join("\n") + "\n")?;
            run_long_answers(&root, &model, config)
        })();
        remove_scratch(&root)?;
        let run = run?;
        let (_, text) = step_result(&model.tool_result_texts()?, 0)?;
        Ok((text, first_line_of(&run.end.stdout, "grep")?))
    };
    let one = long_records(1)?;
    let record = one.first().context("long_records(1) made no line")?;
    let (text, line) = grep_once("live-grep-whole", &one, None)?;
    ensure!(
        text.contains(record.as_str()) && !CUT_NOTICES.iter().any(|notice| text.contains(notice)),
        "a grep of a {}-byte records.jsonl line did not return it whole: {} bytes, ending {:?}",
        record.len(),
        text.len(),
        text.chars().rev().take(200).collect::<String>()
    );
    ensure!(
        field_at(&line, "/truncated").is_null(),
        "the job log marks the whole grep cut: {line}"
    );

    let many = long_records(60)?;
    let first = many.first().context("long_records(60) made no line")?;
    let (text, line) = grep_once("live-grep-byte-cap", &many, None)?;
    let notice = text.lines().rev().find(|line| !line.trim().is_empty());
    ensure!(
        notice.is_some_and(
            |notice| notice.starts_with("[Showing lines 1-") && notice.contains(" limit)")
        ) && text.contains(first.as_str())
            && !text.contains("echo:C0EXAMPLE01/59\""),
        "a grep of {} bytes of matches did not stop at omp's result cap and say so: {} bytes, \
         ending {:?}",
        many.iter().map(String::len).sum::<usize>(),
        text.len(),
        text.chars().rev().take(200).collect::<String>()
    );
    ensure!(
        field_at(&line, "/truncated") == true,
        "the job log does not mark the grep its result cap cut: {line}"
    );

    let (text, line) = grep_once("live-grep-column", &one, Some("grep:\n  maxColumns: 512\n"))?;
    ensure!(
        !text.contains(record.as_str()) && text.contains("Some lines truncated to 512 bytes"),
        "control: a 512-byte grep column did not cut the {}-byte line: {} bytes",
        record.len(),
        text.len()
    );
    ensure!(
        field_at(&line, "/truncated") == true,
        "control: the job log does not mark the cut grep: {line}"
    );
    Ok(())
}

/// How a session that greps one long `records.jsonl` message and then resolves its pointer went:
/// the line, the stand-in `ctx`'s answer to the resolve, each tool result, the event stream and the
/// arguments of each `ctx` call.
struct GrepResolveRun {
    line: String,
    answer: String,
    results: Vec<(String, bool, String)>,
    stdout: String,
    calls: Vec<(Vec<String>, Option<String>)>,
}

/// The pointer of the one message [`grep_then_resolve`] writes.
const LONG_MESSAGE: &str = "echo:C0EXAMPLE01/7";

/// A session under the runner's flags and `policy.yml` whose scripted model greps a
/// `records.jsonl` holding one message whose text is `text_bytes` long, then reads that message
/// with `ctx_resolve` by its pointer. A stand-in `ctx` answers `ctx --json resolve -- <pointer>`
/// with the message whole, and fails any other call.
fn grep_then_resolve(label: &str, text_bytes: usize) -> Result<GrepResolveRun> {
    let omp = pinned_omp()?;
    let root = scratch(label)?;
    let run = (|| {
        let line = serde_json::to_string(&json!({
            "pointer": LONG_MESSAGE,
            "thread": LONG_MESSAGE,
            "ts": "2026-12-16T00:00:00Z",
            "author": "someone",
            "text": format!("long message ’{}", "word ".repeat(text_bytes / 5)),
        }))?;
        let file = root.join("records.jsonl");
        std::fs::write(&file, format!("{line}\n"))?;
        let calls = root.join("ctx-calls");
        let bin = root.join("bin");
        std::fs::create_dir_all(&calls)?;
        std::fs::create_dir_all(&bin)?;
        let record: Value = serde_json::from_str(&line)?;
        let answer = serde_json::to_string(&json!({
            "version": 1,
            "command": "resolve",
            "data": {"results": [{"input": LONG_MESSAGE, "records": [record]}]},
        }))? + "\n";
        let answer_file = root.join("resolve-answer.json");
        std::fs::write(&answer_file, &answer)?;
        write_executable(
            &bin.join("ctx"),
            &answering_cli(
                &calls,
                &[(format!("--json resolve -- {LONG_MESSAGE}"), answer_file)],
                "echo \"no answer for: $*\" >&2; exit 9",
            ),
        )?;
        let model = FakeModel::start(vec![
            json!({"tool": "grep", "input": {"pattern": format!("\"pointer\":\"{LONG_MESSAGE}\""), "path": file.display().to_string()}}),
            json!({"tool": "ctx_resolve", "input": {"pointers": [LONG_MESSAGE]}}),
            json!({"text": "done"}),
        ])?;
        let path = std::env::var("PATH").unwrap_or_default();
        let end = run_session(
            &omp,
            &root,
            &model,
            "Run the scripted probe.",
            &[("PATH", &format!("{}:{path}", bin.display()))],
            &[],
        )?;
        Ok(GrepResolveRun {
            line,
            answer,
            results: model.tool_result_texts()?,
            stdout: end.stdout,
            calls: calls_received(&calls),
        })
    })();
    remove_scratch(&root)?;
    run
}

/// Under the shipped policy, a `records.jsonl` message longer than the about 46 KB grep keeps of
/// one line comes back from a grep as a window around its match, with omp's column notice, and its
/// job-log line is marked `truncated`. The session then reads that message whole with
/// `ctx_resolve` by its pointer, as `long-reads.md` tells it to: the tool runs
/// `ctx --json resolve -- <pointer>` and returns its answer whole, and that call's job-log line has
/// no `truncated`. The control is a 40,000-byte message, under that room, which the same grep
/// returns whole with no notice, so the window comes from the length. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_resolves_a_records_line_too_long_for_grep() -> Result<()> {
    let run = grep_then_resolve("live-grep-too-long", 60_000)?;
    let (_, grepped) = step_result(&run.results, 0)?;
    ensure!(
        !grepped.contains(&run.line) && grepped.contains("Some lines truncated to "),
        "a grep of a {}-byte records.jsonl line did not come back as a window with omp's notice: \
         {} bytes, ending {:?}",
        run.line.len(),
        grepped.len(),
        grepped.chars().rev().take(200).collect::<String>()
    );
    let grep_line = first_line_of(&run.stdout, "grep")?;
    ensure!(
        field_at(&grep_line, "/truncated") == true,
        "the job log does not mark the windowed grep: {grep_line}"
    );
    let (error, resolved) = step_result(&run.results, 1)?;
    ensure!(
        !error && resolved.trim_end() == run.answer.trim_end(),
        "ctx_resolve did not return the message whole: error {error}, {} of {} bytes",
        resolved.len(),
        run.answer.len()
    );
    ensure!(
        run.calls
            == [(
                ["--json", "resolve", "--", LONG_MESSAGE]
                    .map(str::to_owned)
                    .to_vec(),
                None
            )],
        "the stand-in ctx was called otherwise: {:?}",
        run.calls
    );
    let resolve_line = first_line_of(&run.stdout, "ctx_resolve")?;
    ensure!(
        field_at(&resolve_line, "/truncated").is_null(),
        "the job log marks the whole resolve cut: {resolve_line}"
    );

    let control = grep_then_resolve("live-grep-under-room", 40_000)?;
    let (_, grepped) = step_result(&control.results, 0)?;
    ensure!(
        grepped.contains(&control.line)
            && !CUT_NOTICES.iter().any(|notice| grepped.contains(notice)),
        "control: a grep of a {}-byte records.jsonl line, under grep's room for one line, did not \
         return it whole: {} bytes",
        control.line.len(),
        grepped.len()
    );
    Ok(())
}

/// A worker session that reads past omp's compaction threshold compacts and goes on: its later
/// read still arrives whole, and it ends with its final answer. The model is answered by the order
/// of its requests, since compaction drops tool results from the history it sends. Its control,
/// the same session with compaction off, does not compact, so the main assertion can fail. No
/// model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_long_live_worker_session_compacts_and_finishes_under_no_session() -> Result<()> {
    the_runner_keeps_no_transcript()?;
    let steps = || {
        vec![
            json!({"tool": "ctx_rules", "input": {}}),
            json!({"tool": "ctx_record_show", "input": {"path": "decisions/big.md"}}),
            json!({"tool": "ctx_resolve", "input": {"pointers": ["echo:C0EXAMPLE01/1"], "thread": true, "newest": 200}, "input_tokens": 160_000}),
            json!({"tool": "ctx_record_show", "input": {"path": "decisions/after.md"}}),
            json!({"text": "done"}),
        ]
    };
    let events = |stdout: &str| -> Vec<Value> {
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    };
    let compactions = |events: &[Value]| -> (Option<usize>, Option<usize>) {
        let start = events
            .iter()
            .position(|event| field_at(event, "/type") == "auto_compaction_start");
        let end = events.iter().position(|event| {
            field_at(event, "/type") == "auto_compaction_end"
                && field_at(event, "/aborted") != true
                && !field_at(event, "/result").is_null()
        });
        (start, end)
    };

    let model = FakeModel::start_in_order(steps())?;
    let root = scratch("live-compaction")?;
    let run = run_long_answers(
        &root,
        &model,
        Some("compaction:\n  thresholdTokens: 150000\n"),
    );
    remove_scratch(&root)?;
    let run = run?;
    let stream = events(&run.end.stdout);
    let (start, end) = compactions(&stream);
    ensure!(
        matches!((start, end), (Some(start), Some(end)) if start < end),
        "the session did not compact and finish compacting (start {start:?}, end {end:?}): {:?}",
        stream
            .iter()
            .filter(|event| field_at(event, "/type") == "auto_compaction_end")
            .collect::<Vec<_>>()
    );
    let (error, text) = step_result(&model.tool_result_texts()?, 3)?;
    ensure!(
        !error && text == answer(&run, "after")?,
        "the read after compaction did not arrive whole: {} bytes",
        text.len()
    );
    let last = stream
        .iter()
        .rfind(|event| {
            field_at(event, "/type") == "message_end"
                && field_at(event, "/message/role") == "assistant"
        })
        .context("the session wrote no model turn")?;
    ensure!(
        field_at(last, "/message/content/0/text") == "done",
        "the session did not end with its final answer: {last}"
    );

    let model = FakeModel::start_in_order(steps())?;
    let root = scratch("live-compaction-off")?;
    let run = run_long_answers(
        &root,
        &model,
        Some("compaction:\n  enabled: false\n  thresholdTokens: 150000\n"),
    );
    remove_scratch(&root)?;
    let (start, _) = compactions(&events(&run?.end.stdout));
    ensure!(
        start.is_none(),
        "control: the session compacted with compaction off, so the test cannot tell"
    );
    Ok(())
}

/// The time limit a live probe gives its session in place of the cycle's: long enough for omp to
/// start and send its first request on a loaded machine, where the live probes run side by side,
/// and short against the probe's slow step, [`SLOW_STEP_SECONDS`].
const PROBE_TIME_LIMIT: &str = "30s";
/// How long the probe's slow step takes: far past [`PROBE_TIME_LIMIT`]. omp stops waiting for it
/// at the time limit, so it does not lengthen the probe.
const SLOW_STEP_SECONDS: u32 = 300;

/// A session under `run-cycle.sh`'s flags with [`PROBE_TIME_LIMIT`] in place of the cycle's, whose
/// `ctx` takes `ctx_seconds` to answer, against a model scripted with `steps`.
fn run_timed_session(label: &str, steps: Vec<Value>, ctx_seconds: u32) -> Result<SessionEnd> {
    let omp = pinned_omp()?;
    let root = scratch(label)?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    // `exec`, so the stand-in is one process, as a real `ctx` is: omp's abort kills it and its
    // standard output closes, where a `sleep` child of a killed `sh` would hold it open.
    write_executable(
        &bin.join("ctx"),
        &format!("#!/bin/sh\nexec sleep {ctx_seconds}\n"),
    )?;
    let model = FakeModel::start(steps)?;
    let path = std::env::var("PATH").unwrap_or_default();
    let end = run_omp(
        &omp,
        &root,
        &model,
        "Run the scripted probe.",
        &[("PATH", &format!("{}:{path}", bin.display()))],
        &["--max-time", PROBE_TIME_LIMIT],
    );
    remove_scratch(&root)?;
    end
}

/// The pinned omp's time limit (`--max-time`, which `run-cycle.sh` passes) stops a session at the
/// next turn boundary. When it passes while a tool runs, omp aborts the tool, ends the session
/// without the model's final answer and still exits 0 (`agent-loop.ts:1906-1909`,
/// `print-mode.ts:608-614,698-699` at the pinned release). The runner reads that from omp's own
/// events and fails the job with one line naming the time limit.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_its_time_limit_stops_after_a_tool_call_fails_the_job() -> Result<()> {
    let end = run_timed_session(
        "live-time-limit-tool",
        vec![json!({"tool": "ctx_rules", "input": {}})],
        SLOW_STEP_SECONDS,
    )?;
    ensure!(
        end.status.code() == Some(0),
        "the pinned omp no longer exits 0 when its time limit stops a session after a tool call \
         (it exited with {}), so this probe no longer covers the case run-cycle.sh reads omp's \
         events for: {}",
        end.status,
        end.stderr
    );
    let verdict = runner_verdict(&[Attempt {
        status: 0,
        events: &end.stdout,
    }])?;
    ensure!(
        !verdict.status.success() && verdict.lines_saying(TIME_LIMIT).len() == 1,
        "the runner did not fail, with one line naming the time limit, a session its time limit \
         stopped after a tool call ({}): {}\nomp's events:\n{}",
        verdict.status,
        verdict.stderr,
        end.stdout
    );
    Ok(())
}

/// When the time limit passes while the model is still answering, the pinned omp aborts the
/// request and exits 1; the runner names the time limit as the reason, in one line.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_its_time_limit_stops_while_the_model_answers_says_so() -> Result<()> {
    let end = run_timed_session(
        "live-time-limit-model",
        vec![json!({"text": "A slow answer.", "delay_ms": u64::from(SLOW_STEP_SECONDS) * 1000})],
        0,
    )?;
    ensure!(
        end.status.code() == Some(1),
        "the pinned omp did not exit 1 when its time limit passed while the model answered \
         (it exited with {}): {}",
        end.status,
        end.stderr
    );
    let verdict = runner_verdict(&[Attempt {
        status: 1,
        events: &end.stdout,
    }])?;
    ensure!(
        verdict.status.code() == Some(1) && verdict.lines_saying(TIME_LIMIT).len() == 1,
        "the runner did not fail with omp's status and one line naming the time limit ({}): \
         {}\nomp's events:\n{}",
        verdict.status,
        verdict.stderr,
        end.stdout
    );
    Ok(())
}

/// The pinned omp exits 0, too, when its model keeps answering with nothing: it asks again a few
/// times, then ends the session on the empty answer (`turn-recovery.ts:1695-1748`). An answer is
/// nothing when `String.trim()` leaves it empty, so U+FEFF alone is nothing too. The runner reads
/// that from omp's own events and fails the job.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_whose_model_answers_with_nothing_fails_the_job() -> Result<()> {
    let omp = pinned_omp()?;
    for (answer, label) in [("", "live-empty-answer"), ("\u{feff}", "live-bom-answer")] {
        let model = FakeModel::start(vec![json!({ "text": answer })])?;
        let root = scratch(label)?;
        let end = run_omp(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
        remove_scratch(&root)?;
        let end = end?;
        ensure!(
            end.status.code() == Some(0),
            "the pinned omp no longer exits 0 when its model keeps answering {answer:?} (it exited \
             with {}), so this probe no longer covers the case run-cycle.sh reads omp's events \
             for: {}",
            end.status,
            end.stderr
        );
        let verdict = runner_verdict(&[Attempt {
            status: 0,
            events: &end.stdout,
        }])?;
        ensure!(
            !verdict.status.success() && verdict.lines_saying("did not finish").len() == 1,
            "the runner did not fail, with one line saying the session did not finish, a session \
             whose model answered {answer:?} ({}): {}\nomp's events:\n{}",
            verdict.status,
            verdict.stderr,
            end.stdout
        );
    }
    Ok(())
}

/// A gateway that fails inside a started stream with an error type omp does not know ends the
/// pinned omp's session at once: omp records the turn with stop reason "error", errorId 0 and no
/// status, does not retry it (retry.* covers only errors it classifies as transient), and exits 1.
/// That is the turn the failed cycle of 2026-11-03 ended on. The runner gives such a session one
/// fresh session, which here finishes, and its job log names the error's class, `other`, and none
/// of the gateway's prose.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_a_gateway_error_ends_gets_one_fresh_session() -> Result<()> {
    let omp = pinned_omp()?;
    let model = FakeModel::start(vec![json!({"stream_error": "unknown_gateway_error"})])?;
    let root = scratch("live-model-error")?;
    let end = run_omp(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
    remove_scratch(&root)?;
    let end = end?;
    let last = end
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .rfind(|event| {
            field_at(event, "/type") == "message_end"
                && field_at(event, "/message/role") == "assistant"
        })
        .context("the pinned omp wrote no model turn")?;
    ensure!(
        end.status.code() == Some(1)
            && field_at(&last, "/message/stopReason") == "error"
            && field_at(&last, "/message/errorId") == 0,
        "the pinned omp no longer ends the session, with status 1 and an unclassified error turn, \
         on a gateway error it does not know (it exited with {}, last turn {last}), so this probe \
         no longer covers the case the runner retries: {}",
        end.status,
        end.stderr
    );

    let log = summarized(&end.stdout)?;
    let text = serde_json::to_string(&log)?;
    let classes: Vec<Value> = lines_of(&log, "message_end")?
        .iter()
        .map(|turn| field_at(turn, "/message/errorClass").clone())
        .filter(|class| !class.is_null())
        .collect();
    ensure!(
        classes == vec![json!("other")] && !text.contains("SECRET"),
        "the job log does not name the gateway error's class, other, once and none of its prose: \
         {text}"
    );

    // The fresh session finishes, giving the one message the runner's pending read lists a
    // disposition, so the runner passes its window.
    let finished = format!(
        "{}\n{}\n",
        json!({"type": "session", "version": 3, "id": "retry-session"}),
        json!({"type": "message_end", "message": {
            "role": "assistant", "stopReason": "stop",
            "content": [{"type": "text", "text": disposed("Handled 1 window.")}]
        }})
    );
    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &end.stdout,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ])?;
    ensure!(
        verdict.status.success()
            && verdict.sessions == 2
            && verdict
                .lines_saying("ended on a model error (errorClass other)")
                .len()
                == 1,
        "the runner did not give the session the gateway error ended one fresh session that \
         finished ({}, {} sessions): {}",
        verdict.status,
        verdict.sessions,
        verdict.stderr
    );
    Ok(())
}

/// Every regular file under `dir`, links not followed, that holds `token`, but for `skip`.
fn files_holding(dir: &Path, token: &[u8], skip: &[&Path]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            found.extend(files_holding(&path, token, skip)?);
        } else if kind.is_file()
            && !skip.contains(&path.as_path())
            && std::fs::read(&path)?
                .windows(token.len())
                .any(|window| window == token)
        {
            found.push(path.display().to_string());
        }
    }
    Ok(found)
}

/// Every session runs as one user, and what one session's model said or ran (a worker's verdict
/// lines among it) must reach no file another session could read. With no transcript, omp keeps
/// none of it anywhere it writes: HOME, its data, state and cache directories (the image's
/// XDG directories, which the session's user can write) and scratch. The control runs the same
/// session with `--session-dir` in place of `--no-session`, and the same search finds the text.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_leaves_no_model_or_tool_text_on_disk() -> Result<()> {
    let omp = pinned_omp()?;
    let token = format!("ctx-text-probe-{}", std::process::id());
    let search = |label: &str, keep_transcript: bool| -> Result<Vec<String>> {
        let root = scratch(label)?;
        let model = FakeModel::start(vec![
            json!({"tool": "ctx_search", "input": {"query": token}}),
            json!({"text": format!("record-review {{\"thread\":\"{token}\"}}")}),
        ])?;
        let xdg = root.join("xdg");
        let data = xdg.join("data").display().to_string();
        let state = xdg.join("state").display().to_string();
        let cache = xdg.join("cache").display().to_string();
        let sessions = root.join("sessions").display().to_string();
        let end = run_omp_with(
            &omp,
            &root,
            &model,
            "Run the scripted probe.",
            &[
                ("XDG_DATA_HOME", &data),
                ("XDG_STATE_HOME", &state),
                ("XDG_CACHE_HOME", &cache),
            ],
            |arguments| {
                if keep_transcript {
                    arguments.retain(|word| word != "--no-session");
                    arguments.extend(["--session-dir".to_owned(), sessions.clone()]);
                }
            },
        )?;
        let stdout = root.join("omp.stdout");
        let stderr = root.join("omp.stderr");
        let found = files_holding(&root, token.as_bytes(), &[&stdout, &stderr]);
        let answered = end
            .stdout
            .contains(&format!("record-review {{\\\"thread\\\":\\\"{token}"));
        let searched = model
            .tool_results()?
            .iter()
            .any(|(id, _, _)| id == "toolu_0");
        remove_scratch(&root)?;
        ensure!(
            end.status.success() && answered && searched,
            "{label}: the session did not run its tool and answer (exit {}): {}",
            end.status,
            end.stderr
        );
        found
    };
    let closed = search("live-no-transcript", false)?;
    ensure!(
        closed.is_empty(),
        "a session with no transcript left its model's or tool's text in {closed:?}"
    );
    let open = search("live-transcript-control", true)?;
    ensure!(
        !open.is_empty(),
        "with --session-dir the search found no transcript, so it proves nothing"
    );
    Ok(())
}

/// A worker's capture is omp's whole event stream, one JSON event a line, and the runner reads the
/// worker's verdicts from every line of it: of the two records the live session judged, the one it
/// updated is not reviewed, and the one it left unchanged is, though the worker's assignment does
/// not list it. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_workers_verdicts_decide_what_is_reviewed() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-review-items")?;
    let verdict = |record: &str, verdict: &str| json!({"thread":"A","record":record,"verdict":verdict,"reason":"current","evidence":["echo:C0EXAMPLE01/1"]});
    let answer = format!(
        "record-review {}\nrecord-review {}\nthread-result {}",
        verdict("decisions/x.md", "updated"),
        verdict("decisions/y.md", "unchanged"),
        json!({"done":[],"notes":[]})
    );
    let model = FakeModel::start(vec![
        json!({"tool": "ctx_rules", "input": {}}),
        json!({ "text": answer }),
    ])?;
    let queued = run_session(&omp, &root, &model, "Run the scripted probe.", &[], &[])
        .and_then(|end| review_queue(&root, &end.stdout));
    remove_scratch(&root)?;
    assert_eq!(
        queued?,
        json!([{"record":"decisions/y.md","worker":"worker","threads":["A"],"attempts":0}])
    );
    Ok(())
}

/// What the runner's `review_items` queues for review from a worker named `worker` whose capture
/// is `events` and whose assignment lists `decisions/x.md` in thread A, every record being open.
fn review_queue(root: &Path, events: &str) -> Result<Value> {
    let lines = events
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    ensure!(
        lines > 2 && events.contains("record-review "),
        "the session's stream is not a capture of many events holding the verdicts: {events}"
    );
    std::fs::write(root.join("worker.events.json"), events)?;
    std::fs::write(
        root.join("worker.threads.json"),
        json!({"threads":[{"thread_key":"A","records":["decisions/x.md"]}]}).to_string(),
    )?;
    let out = Command::new("sh")
        .args(["-eu", "-c"])
        .arg(format!(
            "{}\nround=1\nnonce=0123456789abcdef0123456789abcdef\n{}\n{}\nctx() {{ printf '%s\\n' '{{\"data\":{{\"frontmatter\":{{\"type\":\"decision\",\"status\":\"open\"}}}}}}'; }}\nreview_items \"$1/worker\" 0",
            crate::fixtures::runner_lib_setting(),
            crate::fixtures::script_function("report_unbalanced_wrappers")?,
            crate::fixtures::script_function("review_items")?
        ))
        .arg("sh")
        .arg(root)
        .output()?;
    ensure!(
        out.status.success(),
        "review_items failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).context("review_items' answer")
}
