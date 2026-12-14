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
/// the script. A step with `delay_ms` holds its answer back that long, as a slow model does. A
/// step with `stream_error` answers `200` and starts the message, then sends an `error` event of
/// that type in the stream, as a gateway that fails after the response has begun does.
struct FakeModel {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    /// The path, model, `Authorization` and `X-Api-Key` of every request, in arrival order.
    routes: Arc<Mutex<Vec<Value>>>,
    sightings: Arc<Mutex<Vec<String>>>,
}

impl FakeModel {
    fn start(steps: Vec<Value>) -> Result<Self> {
        Self::serve(steps, None)
    }

    /// Also looks, each time the session asks the model, for a running process whose command
    /// line holds `token`, and keeps every one it sees.
    fn start_watching(steps: Vec<Value>, token: String) -> Result<Self> {
        Self::serve(steps, Some(token))
    }

    fn serve(steps: Vec<Value>, watch: Option<String>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let routes = Arc::new(Mutex::new(Vec::new()));
        let sightings = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let route_log = Arc::clone(&routes);
        let sighted = Arc::clone(&sightings);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let (Some(token), Ok(mut sighted)) = (&watch, sighted.lock()) {
                    sighted.extend(processes_holding(token));
                }
                let _ = serve_one(stream, &steps, &seen, &route_log);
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

    /// The argument names the session offered the model for the tool `name`.
    fn tool_fields(&self, name: &str) -> Result<Vec<String>> {
        let tools = self.offered_tools()?;
        let tool = tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
            .with_context(|| format!("the session never offered the model `{name}`"))?;
        Ok(tool
            .pointer("/input_schema/properties")
            .and_then(Value::as_object)
            .map_or_default(|properties| properties.keys().cloned().collect()))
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
    let answer = if offers_tools {
        steps
            .get(done)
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
            "id": format!("msg_{done}"), "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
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
            "content_block": {"type": "tool_use", "id": format!("toolu_{done}"), "name": tool, "input": {}}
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
    let mut child = Command::new(omp)
        .args(&arguments)
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", ctx_dir.display()))
        .env("HOME", &home)
        .env("TMPDIR", root)
        .env("CTX_MEMORY", repo().join("starter"))
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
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
/// the shell, and move the marker, which only the runner does. `ctx rules` and `ctx record show`
/// still run, and so does `ctx resolve` with a pointer in single quotes, as a Matrix pointer,
/// which holds a `$`, must be given. No model is called.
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
        json!({"tool": "bash", "input": {"command": "ctx rules"}}),
        json!({"tool": "bash", "input": {"command": "ctx record show index.md"}}),
        json!({"tool": "bash", "input": {"command": "ctx record put index.md /etc/hostname"}}),
        json!({"tool": "bash", "input": {"command": "ctx resolve 'matrix:!room:example.org/$event'"}}),
        json!({"tool": "bash", "input": {"command": "ctx marker advance 20261102T080000Z-0001"}}),
    ])?;
    let root = scratch("live")?;
    let outcome = run_session(&omp, &root, &model, "Run the scripted probe.", &[], &[]);
    remove_scratch(&root)?;
    outcome?;

    assert_eq!(
        model.tool_names()?.into_iter().collect::<BTreeSet<_>>(),
        [
            "bash",
            "read",
            "grep",
            "glob",
            "todo",
            "ctx_record_put",
            "ctx_record_rm"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>(),
        "the session holds a different set of tools than run-cycle.sh names"
    );
    // A service run hands its command to omp's launch broker, which keeps the program it runs in
    // records under omp's state directory, where the session can write. policy.yml turns the
    // mode off, so the bash tool takes no service name.
    let bash_fields = model.tool_fields("bash")?;
    ensure!(
        !bash_fields
            .iter()
            .any(|field| field == "name" || field == "ready"),
        "the session's bash tool can start a service: {bash_fields:?}"
    );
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
    for (step, what) in [
        (2, "read ssh://example.com/etc/hostname"),
        (3, "ctx a/../…/bin/sh"),
        (4, "curl"),
        (7, "ctx record put index.md /etc/hostname"),
        (9, "ctx marker advance"),
    ] {
        let (error, text) = result(step)?;
        ensure!(
            error && text.contains("requires approval") && !text.contains("escaped-ctx"),
            "`{what}` was not stopped at the approval gate: {text}"
        );
    }
    let (_, text) = result(5)?;
    ensure!(
        text.contains("Tree rules") && !text.contains("requires approval"),
        "`ctx rules` did not run, so the probe above refuses everything and proves nothing: {text}"
    );
    let (_, text) = result(6)?;
    ensure!(
        text.contains("This index links every sample record")
            && !text.contains("requires approval"),
        "`ctx record show index.md` did not print the record: {text}"
    );
    let (_, text) = result(8)?;
    ensure!(
        !text.contains("requires approval") && text.contains("matrix:!room:example.org/$event"),
        "`ctx resolve` with a quoted Matrix pointer did not reach ctx whole: {text}"
    );
    Ok(())
}

/// No command the session runs becomes a background job.
///
/// omp backgrounds a command that outlives its threshold and hands the model a job id; the
/// model can then end its turn waiting for a result, and print mode cancels every running job
/// as it exits and still exits 0, so the session writes nothing and the execution is lost.
/// That is what a restarted server cost the deployment on 2026-11-01, when the two reads a
/// maintenance pass opened with took 163 s each. policy.yml turns auto-backgrounding and async
/// bash off, so a slow command holds its turn and ends at the bash tool's own deadline, as an
/// error the model reads and the job log keeps. The stand-in `ctx` here never answers, as a
/// server behind its own first index build did not. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_session_waits_for_a_slow_command_rather_than_backgrounding_it() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-no-background")?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("ctx"), "#!/bin/sh\nexec sleep 30\n")?;
    // A deadline of five seconds leaves omp four to wait in before it would background the
    // call (`min(thresholdMs, timeoutMs - 1000)`), so a probe that would be backgrounded is
    // backgrounded here in four seconds rather than in sixty.
    let model = FakeModel::start(vec![
        json!({"tool": "bash", "input": {"command": "ctx rules", "timeout": 5}}),
        json!({"tool": "bash", "input": {"command": "ctx rules", "timeout": 5, "async": true}}),
        json!({"text": "The script is finished."}),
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
    remove_scratch(&root)?;
    outcome?;

    let fields = model.tool_fields("bash")?;
    ensure!(
        !fields.iter().any(|field| field == "async"),
        "the session's bash tool offers the model a background job: {fields:?}"
    );
    let results = model.tool_results()?;
    for step in 0..2 {
        let (error, text) = results
            .iter()
            .find(|(id, _, _)| *id == format!("toolu_{step}"))
            .map(|(_, failed, text)| (*failed, text.clone()))
            .with_context(|| {
                format!("the session sent back no result for step {step}: {results:?}")
            })?;
        ensure!(
            !text.contains("Backgrounded as job"),
            "step {step} became a background job the session would wait for: {text}"
        );
        ensure!(error, "step {step} did not end as an error: {text}");
    }
    let (_, first) = results
        .first()
        .map(|(_, failed, text)| (*failed, text.clone()))
        .context("the session sent back no result at all")?;
    ensure!(
        first.to_lowercase().contains("timed out"),
        "the slow command did not end at the bash tool's deadline: {first}"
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
if [ "$verb" = rm ]; then echo stored; exit 0; fi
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
        (words(&["record", "rm", "--", "decisions/probe.md"]), None),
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

fn record_change_evidence_reaches_the_runner(events: &str) -> Result<()> {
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
    let changes: Value = serde_json::from_slice(&out.stdout)?;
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
/// directory. Every call is refused, nothing lands, and nothing named runs; `ctx rules` still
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
            json!({"tool": "bash", "input": {"command": "ctx rules"}}),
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
            "bash,read,grep,glob,todo,write,edit,ctx_record_put,ctx_record_rm",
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
        "`ctx rules` did not run, so the refusals above prove nothing: {text}"
    );
    Ok(())
}

/// omp starts every MCP server a configuration file in its working directory names, before the
/// session's first turn; policy.yml's `mcp.enableProjectConfig: false` drops those files. A
/// `.mcp.json` in the session's directory that names a program is not read: the program never
/// runs, while `ctx rules` still does. No model is called.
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
        vec![json!({"tool": "bash", "input": {"command": "ctx rules"}})],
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
        "`ctx rules` did not run, so the probe proves nothing: {text}"
    );
    Ok(())
}

/// A maintenance pass's chunk runs in a session like a cycle's, under the prompt `run-cycle.sh
/// maintain waiting-on` gives a chunk: the session reads the pass's instructions where the prompt
/// sends it and its chunk's records file, and every command those instructions name runs under
/// the cycle's policy. The scripted model reads the instructions and the records file, shows the
/// record and resolves a pointer with its thread; none of them is stopped at the approval gate.
/// It ends with its report and the completion line, and the runner reads omp's own events of that
/// as a finished chunk and the pass as done. No model is called.
#[test]
#[ignore = "drives the omp release runner/omp.lock pins; CI runs it with CTX_TEST_OMP naming that binary"]
fn a_live_maintenance_session_reads_its_pass_and_runs_its_commands() -> Result<()> {
    let omp = pinned_omp()?;
    let root = scratch("live-maintain")?;
    let records = root.join("live-maintain.c1.records.json");
    let record = open_record("decisions/record-provenance.md", &[]);
    let mut results = Vec::new();
    let outcome = (|| -> Result<SessionEnd> {
        std::fs::write(
            &records,
            json!({"pass": "waiting-on", "records": [{"path": "decisions/record-provenance.md", "sha256": record.get("sha256")}]})
                .to_string(),
        )?;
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
            json!({"tool": "bash", "input": {"command": "ctx record show decisions/record-provenance.md"}}),
            json!({"tool": "bash", "input": {"command": "ctx resolve --thread slack:C0EXAMPLE01/1700000000.000001"}}),
            json!({"text": report}),
        ])?;
        let end = run_omp(&omp, &root, &model, &prompt, &[], &[])?;
        ensure!(
            end.status.success(),
            "omp exited with {}: {}",
            end.status,
            end.stderr
        );
        model.check_gateway_route()?;
        results = model.tool_results()?;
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
        !error && !text.contains("requires approval") && text.contains("type: decision"),
        "`ctx record show` did not print the record: {text}"
    );
    let (_, text) = result(3)?;
    ensure!(
        !text.contains("requires approval"),
        "`ctx resolve --thread` was stopped at the approval gate: {text}"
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
/// told of, is withheld), each ctx subcommand run at the shell and the record path it names, and
/// nothing the commands printed.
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
            "bash",
            "record show",
            ["decisions/record-provenance.md"],
            null
        ]),
        json!(["bash", "resolve", null, null]),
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
    write_executable(
        &bin.join("ctx"),
        &format!("#!/bin/sh\nsleep {ctx_seconds}\necho 'Tree rules'\n"),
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
        vec![json!({"tool": "bash", "input": {"command": "ctx rules"}})],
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
            json!({"tool": "bash", "input": {"command": format!("ctx search '{token}'")}}),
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
        json!({"tool": "bash", "input": {"command": "ctx rules"}}),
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
