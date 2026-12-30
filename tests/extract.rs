//! `ctx extract`: one thread's unit, one model call for the answer and one for the statuses it
//! gives, the answer checked, and the thread's records written in one stamped change. Each test
//! runs a real server on a tree whose windows it writes itself, and a fake Messages API that
//! answers fixed `submit_verdicts` and `check_statuses` calls and counts what it was asked; no test
//! calls a model.

mod support;

#[path = "extract/calendar.rs"]
mod calendar;
#[path = "extract/causes.rs"]
mod causes;
#[path = "extract/flow.rs"]
mod flow;
#[path = "extract/keys.rs"]
mod keys;
#[path = "extract/runner.rs"]
mod runner;
#[path = "extract/status.rs"]
mod status;
#[path = "extract/writes.rs"]
mod writes;

use std::collections::VecDeque;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use support::fake_http::{self, Response};
use support::{commit, ctx_remote, git, scratch, Local, ScratchDir, Server};

/// One source of each kind the extractor reads.
const CONFIG: &str = r#"version = 1
id = "extract-test"

[[sources]]
id = "slack"
kind = "slack"

[[sources]]
id = "github"
kind = "github"
person_login = "ada"
agent_logins = ["*-agent"]

[[sources]]
id = "gmail"
kind = "gmail"

[[sources]]
id = "drive"
kind = "drive"

[[sources]]
id = "calendar"
kind = "calendar"
"#;

/// The extractor's settings: who is a colleague, which streams are transcripts, and one filter
/// rule for a build farm's requests.
const EXTRACT: &str = r#"[tiers]
email_domains = ["example.com"]
github_user_ids = ["583231"]
github_logins = ["kim-lee"]
slack_user_ids = ["U0KIM"]

[meetings]
transcript_streams = ["meet"]

[[filter]]
name = "build-requests"
repository = "example-org/widgets"
pattern = "^Build request:"
"#;

/// The window the question thread is in.
const W1: &str = "20261030T120000Z-0000";
/// A question asked in a Slack channel.
const ROOT_Q: &str = "slack:C0EXAMPLE01/1793000000.000100";
/// A colleague's reply that answers it.
const REPLY_Q: &str = "slack:C0EXAMPLE01/1793003600.000100";
const ANSWER_QUOTE: &str = "The widget release launches on November 12";
const QUESTION: &str = "questions/launch-date.md";
const QUESTION_TEXT: &str = "---\ntype: question\nstatus: open\ntitle: When does the widget release launch?\nquestion: When does the widget release launch?\nrevisit_by: 2026-11-13\nowner: Kim Lee\nquotes:\n  - quote: \"Could someone confirm the launch date for the widget release?\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 1\n---\nAsked in the release channel.\n";

/// The model the runner's example model file names, and its prices.
const MODEL: &str = "anthropic/example-model";

/// The cost of the fake model's usage at the example model file's prices: 19,900 input tokens at
/// $3, 8,800 cache reads at $0.30 and 1,500 output tokens at $15, per million.
const FIXTURE_COST: f64 = 0.08484;

/// The variables a remote client run is started without, as `ctx_remote` starts one: a tree, a
/// cloud identity and an agent session the test does not name.
const CLIENT_UNSET: [&str; 9] = [
    "CTX_MEMORY",
    "CTX_IMPERSONATE_SA",
    "CTX_SERVER_AUDIENCE",
    "GCE_METADATA_HOST",
    "CTX_IAM_CREDENTIALS_URL",
    "CTX_SESSION",
    "OMP_SESSION_ID",
    "PI_SESSION_ID",
    "CLAUDE_CODE_SESSION_ID",
];

/// The headers a passing proxy neither forwards nor copies back: each hop's own.
const HOP_HEADERS: [&str; 4] = ["host", "content-length", "connection", "transfer-encoding"];

/// A loopback Messages API. It answers each `submit_verdicts` call with the next queued answer (the
/// last one repeats), runs the hook queued for that call first, and keeps every such request. It
/// answers each `check_statuses` call with the next queued check, or, with none queued, by supporting
/// every proposal, and keeps those requests apart: [`FakeModel::calls`] counts the calls for an
/// answer alone, so a test that is not about the check of statuses reads as if there were none.
struct FakeModel {
    address: SocketAddr,
    state: Arc<Mutex<ModelState>>,
}

type Hook = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Default)]
struct ModelState {
    answers: Vec<(u16, Value)>,
    requests: Vec<(fake_http::Recorded, Value)>,
    hooks: VecDeque<Option<Hook>>,
    /// What the next `check_statuses` calls are answered with, each used once.
    checks: VecDeque<(u16, Value)>,
    /// The body of each `check_statuses` request.
    checked: Vec<Value>,
    /// Why a hook failed: the call it ran in was answered anyway, and [`FakeModel::calls`]
    /// fails, so no test reads a client's resend as the extractor's.
    failures: Vec<String>,
}

impl FakeModel {
    fn start() -> Result<Self> {
        let state = Arc::new(Mutex::new(ModelState::default()));
        let serving = Arc::clone(&state);
        let address = fake_http::serve("the fake Messages API", move |request, body| {
            let (hook, answer) = {
                let mut state = serving
                    .lock()
                    .map_err(|_| anyhow!("the fake model's state is poisoned"))?;
                if request.path != "/v1/messages" {
                    return Ok(Response::json(404, "{}"));
                }
                let sent: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                let refusal = fake_http::messages_refusal(&sent);
                if sent.pointer("/tool_choice/name") == Some(&json!("check_statuses")) {
                    let answer = match state.checks.pop_front() {
                        Some(answer) => answer,
                        None => (
                            200,
                            tool_call("check_statuses", &all_supported(&sent)?, "tool_use"),
                        ),
                    };
                    state.checked.push(sent);
                    if let Some(refusal) = refusal {
                        return Ok(refusal);
                    }
                    (None, answer)
                } else {
                    state.requests.push((request.clone(), sent));
                    if let Some(refusal) = refusal {
                        return Ok(refusal);
                    }
                    let served = state.requests.len();
                    let answer = state
                        .answers
                        .get(served - 1)
                        .or_else(|| state.answers.last())
                        .cloned()
                        .unwrap_or((500, json!({"type": "error"})));
                    (state.hooks.pop_front().flatten(), answer)
                }
            };
            if let Some(hook) = hook {
                if let Err(error) = hook() {
                    serving
                        .lock()
                        .map_err(|_| anyhow!("the fake model's state is poisoned"))?
                        .failures
                        .push(format!("{error:#}"));
                }
            }
            // An error answer asks to be sent again at once, so retries cost the tests no time.
            let response = Response::json(answer.0, answer.1.to_string());
            Ok(if answer.0 == 200 {
                response
            } else {
                response.header("Retry-After", "0")
            })
        })?;
        Ok(Self { address, state })
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, ModelState>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("the fake model's state is poisoned"))
    }

    /// Queues one answer: a `submit_verdicts` call with `input`.
    fn answer(&self, input: &Value) -> Result<()> {
        self.raw(200, tool_answer(input, "tool_use"))
    }

    fn raw(&self, status: u16, body: Value) -> Result<()> {
        self.lock()?.answers.push((status, body));
        Ok(())
    }

    /// Queues what the next check of statuses answers: a `check_statuses` call with `checks`.
    fn check(&self, checks: &Value) -> Result<()> {
        self.raw_check(
            200,
            tool_call("check_statuses", &json!({ "checks": checks }), "tool_use"),
        )
    }

    fn raw_check(&self, status: u16, body: Value) -> Result<()> {
        self.lock()?.checks.push_back((status, body));
        Ok(())
    }

    /// The body of each `check_statuses` request, in order.
    fn checked(&self) -> Result<Vec<Value>> {
        Ok(self.lock()?.checked.clone())
    }

    /// Runs `hook` while the next call that has no hook yet is answered.
    fn hook(&self, hook: Option<Hook>) -> Result<()> {
        self.lock()?.hooks.push_back(hook);
        Ok(())
    }

    fn requests(&self) -> Result<Vec<(fake_http::Recorded, Value)>> {
        Ok(self.lock()?.requests.clone())
    }

    fn calls(&self) -> Result<usize> {
        let state = self.lock()?;
        if !state.failures.is_empty() {
            bail!("a hook of the fake model failed: {:?}", state.failures);
        }
        Ok(state.requests.len())
    }
}

/// The Messages API's answer to a forced `submit_verdicts` call, with fixed usage.
fn tool_answer(input: &Value, stop_reason: &str) -> Value {
    tool_call("submit_verdicts", input, stop_reason)
}

/// The Messages API's answer to a forced call of the tool `name`, with fixed usage.
fn tool_call(name: &str, input: &Value, stop_reason: &str) -> Value {
    json!({
        "id": "msg_fixture", "type": "message", "role": "assistant", "model": "example-model",
        "content": [{"type": "tool_use", "id": "toolu_fixture", "name": name, "input": input}],
        "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 19900, "cache_read_input_tokens": 8800,
                  "cache_creation_input_tokens": 0, "output_tokens": 1500}
    })
}

/// What the `check_statuses` request `body` asks about: the JSON after its user text's first
/// paragraph.
fn asked_statuses(body: &Value) -> Result<Value> {
    let text = body
        .pointer("/messages/0/content/0/text")
        .and_then(Value::as_str)
        .context("a check of statuses has a user text")?;
    let (_, asked) = text
        .split_once("\n\n")
        .context("the user text has a second paragraph")?;
    serde_json::from_str(asked).context("the user text's second paragraph is JSON")
}

/// The entry of a check that supports the proposal `id`.
fn supported(id: &str) -> Value {
    json!({"id": id, "parts": [], "missing": "", "supported": true})
}

/// The input that supports every proposal of the `check_statuses` request `body`.
fn all_supported(body: &Value) -> Result<Value> {
    let asked = asked_statuses(body)?;
    let checks: Vec<Value> = asked
        .get("proposals")
        .and_then(Value::as_array)
        .context("a check of statuses has proposals")?
        .iter()
        .filter_map(|proposal| proposal.get("id").and_then(Value::as_str))
        .map(supported)
        .collect();
    Ok(json!({ "checks": checks }))
}

/// A tree that is a clone of a bare remote, its data directory written straight from fixture
/// windows, a server on it once [`World::start`] runs, and a fake model.
struct World {
    root: ScratchDir,
    model: FakeModel,
    server: Option<Server>,
}

impl World {
    fn new(label: &str) -> Result<Self> {
        let root = scratch(label)?;
        git(
            &root,
            &["init", "--bare", "--initial-branch=main", "remote.git"],
        )?;
        git(&root, &["clone", "--quiet", "remote.git", "tree"])?;
        git(
            &root.join("tree"),
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        )?;
        let world = Self {
            root,
            model: FakeModel::start()?,
            server: None,
        };
        fs::create_dir_all(world.data().join("windows"))?;
        fs::create_dir_all(world.root.join("state"))?;
        fs::write(world.root.join("model-key"), "test-key\n")?;
        world.file("ctx.toml", CONFIG)?;
        world.file("rules.md", "---\ntype: rules\n---\n# Rules\n")?;
        world.file(
            "index.md",
            "---\ntype: index\ntitle: Test graph\n---\n# Test graph\n\n",
        )?;
        world.file("extract.toml", EXTRACT)?;
        let schemas =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reads-tree/tree/schemas");
        for kind in ["question", "commitment", "decision", "meeting", "metric"] {
            world.file(
                &format!("schemas/{kind}.yaml"),
                &fs::read_to_string(schemas.join(format!("{kind}.yaml")))?,
            )?;
        }
        Ok(world)
    }

    fn tree(&self) -> PathBuf {
        self.root.join("tree")
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn file(&self, path: &str, text: &str) -> Result<()> {
        let file = self.tree().join(path);
        fs::create_dir_all(file.parent().context("a tree file has a directory")?)?;
        fs::write(file, text)?;
        Ok(())
    }

    /// Writes a record and links it from `index.md`, so no write finds it an orphan.
    fn record(&self, path: &str, text: &str) -> Result<()> {
        self.file(path, text)?;
        self.link(path)
    }

    /// Links `path` from `index.md`, whether or not the tree holds it yet.
    fn link(&self, path: &str) -> Result<()> {
        let index = self.tree().join("index.md");
        let mut page = fs::read_to_string(&index)?;
        page.push_str("- [[");
        page.push_str(path.strip_suffix(".md").unwrap_or(path));
        page.push_str("]]\n");
        fs::write(index, page)?;
        Ok(())
    }

    /// Writes a completed window `id` holding `records`, each `(source id, record)`.
    fn window(&self, id: &str, records: &[(&str, Value)]) -> Result<()> {
        let dir = self.data().join("windows").join(id);
        fs::create_dir_all(&dir)?;
        let at = window_time(id)?;
        fs::write(
            dir.join("manifest.json"),
            json!({
                "version": 1, "window": id, "generated_at": at, "window_end": at,
                "sources": {}, "warnings": [], "exit_status": "ok"
            })
            .to_string(),
        )?;
        let mut lines = String::new();
        for (source, record) in records {
            lines.push_str(&json!({ "source": source, "record": record }).to_string());
            lines.push('\n');
        }
        fs::write(dir.join("records.jsonl"), lines)?;
        fs::write(dir.join("rendered.md"), "# Window\n")?;
        Ok(())
    }

    /// Commits and pushes the tree, and starts the server with a local listener whose every
    /// caller is the cycle.
    fn start(&mut self) -> Result<()> {
        let tree = self.tree();
        git(&tree, &["add", "."])?;
        commit(&tree, "the starting tree")?;
        git(&tree, &["push", "--quiet", "origin", "main"])?;
        self.server = Some(Server::start(
            &tree,
            &[
                "--local-listen",
                "127.0.0.1:0",
                "--local-caller",
                "Cycle <cycle@example.com>",
            ],
        )?);
        Ok(())
    }

    fn server(&self) -> Result<&Server> {
        self.server.as_ref().context("the server is not started")
    }

    fn origin(&self) -> Result<String> {
        Ok(format!("http://{}", self.server()?.local_address()?))
    }

    /// Runs `ctx extract` as the runner does: a remote client of the server, with the model's
    /// address, key file, model and model file.
    fn extract(&self, arguments: &[&str]) -> Result<Local> {
        self.extract_at(&self.origin()?, arguments, &[])
    }

    /// The environment `ctx extract` runs with as the runner runs it, against the server at
    /// `origin`: the model's address, key file, model and model file.
    fn extract_env(&self, origin: &str) -> Result<Vec<(&'static str, String)>> {
        let text = |path: PathBuf| {
            path.to_str()
                .map(str::to_owned)
                .with_context(|| format!("{} is not UTF-8", path.display()))
        };
        Ok(vec![
            ("CTX_SERVER", origin.to_owned()),
            ("CTX_MODEL_BASE_URL", self.model.url()),
            ("CTX_MODEL", MODEL.to_owned()),
            ("CTX_MODELS_FILE", text(models_file())?),
            ("CTX_MODEL_KEY_FILE", text(self.root.join("model-key"))?),
            ("ANTHROPIC_API_KEY", String::new()),
            ("CTX_MODEL_TOKEN", String::new()),
        ])
    }

    /// Runs `ctx extract` as [`World::extract`] does, against the server at `origin`, with
    /// `environment` added.
    fn extract_at(
        &self,
        origin: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> Result<Local> {
        let mut argv = vec!["extract"];
        argv.extend_from_slice(arguments);
        let base = self.extract_env(origin)?;
        let mut all: Vec<(&str, &str)> = base
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        all.extend_from_slice(environment);
        ctx_remote(&self.root, &all, &argv, None)
    }

    /// Runs `ctx extract` with `arguments` against the server at `origin`, in the environment
    /// [`World::extract_at`] gives it, from a shell that writes its process id to `pid_file` and
    /// then becomes `ctx`, so a stand-in server can kill it by that id.
    fn extract_killable(
        &self,
        origin: &str,
        arguments: &[&str],
        pid_file: &Path,
    ) -> Result<std::process::Output> {
        let mut command = std::process::Command::new("sh");
        command
            .arg("-c")
            .arg("printf '%s\\n' \"$$\" >\"$PID_FILE\" && exec \"$CTX_BIN\" extract \"$@\"")
            .arg("sh")
            .args(arguments)
            .envs(self.extract_env(origin)?)
            .env("PID_FILE", pid_file)
            .env("CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
            .env("TOKIO_WORKER_THREADS", "4")
            .current_dir(&self.root)
            .stdin(std::process::Stdio::null());
        for name in CLIENT_UNSET {
            command.env_remove(name);
        }
        Ok(command.output()?)
    }

    /// A stand-in for the world's server that passes each request on to it, except a change
    /// sent to `/v1/records/change`: on that it kills the process whose id `pid_file` holds,
    /// with `SIGKILL`, and closes the connection with no answer. Its origin.
    fn killing_proxy(&self, pid_file: &Path) -> Result<String> {
        let origin = self.origin()?;
        let pid_file = pid_file.to_path_buf();
        let client = reqwest::blocking::Client::new();
        let passed = |name: &str| !HOP_HEADERS.contains(&name.to_ascii_lowercase().as_str());
        let address = fake_http::serve("the killing proxy", move |request, body| {
            if request.path == "/v1/records/change" {
                let pid = fs::read_to_string(&pid_file)?;
                let killed = std::process::Command::new("kill")
                    .args(["-KILL", pid.trim()])
                    .status()?;
                ensure!(killed.success(), "kill -KILL {} failed", pid.trim());
                bail!("the change is never answered");
            }
            let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
            let mut sent = client
                .request(method, format!("{origin}{}", request.target))
                .body(body.to_vec());
            for (name, value) in request.headers.iter().filter(|(name, _)| passed(name)) {
                sent = sent.header(name, value);
            }
            let answer = sent.send()?;
            let status = answer.status().as_u16();
            let headers = answer
                .headers()
                .iter()
                .filter(|(name, _)| passed(name.as_str()))
                .filter_map(|(name, value)| {
                    Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
                })
                .collect();
            Ok(Response {
                status,
                headers,
                body: answer.bytes()?.to_vec(),
            })
        })?;
        Ok(format!("http://{address}"))
    }

    /// The thread's ledger entry, as the server wrote it.
    fn entry(&self, key: &str) -> Result<Option<Value>> {
        let path = self
            .data()
            .join("threads")
            .join("ledger")
            .join(format!("{:x}.json", sha2::Sha256::digest(key.as_bytes())));
        match fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn forget_entry(&self, key: &str) -> Result<()> {
        let path = self
            .data()
            .join("threads")
            .join("ledger")
            .join(format!("{:x}.json", sha2::Sha256::digest(key.as_bytes())));
        fs::remove_file(path)?;
        Ok(())
    }

    /// A record as the server's tree holds it now.
    fn read(&self, path: &str) -> Result<String> {
        fs::read_to_string(self.tree().join(path)).with_context(|| format!("reading {path}"))
    }

    fn head(&self) -> Result<String> {
        git(&self.tree(), &["rev-parse", "HEAD"])
    }

    /// Posts `body` to the server's `route` as the cycle.
    fn post(&self, route: &str, body: &Value) -> Result<(u16, Value)> {
        let server = self.server()?;
        let reply = server.post(server.local_address()?, route, body, &[])?;
        Ok((reply.status, reply.body))
    }

    /// A hook that rewrites `path` through the server, as another thread's change would.
    fn edit_hook(&self, path: &str, line: &str) -> Result<Hook> {
        let origin = self.origin()?;
        let file = self.tree().join(path);
        let path = path.to_owned();
        let line = line.to_owned();
        Ok(Box::new(move || {
            let before = fs::read_to_string(&file)?;
            let expect = format!("{:x}", sha2::Sha256::digest(before.as_bytes()));
            put(&origin, &path, &format!("{before}{line}\n"), &expect)
        }))
    }

    /// A hook that creates the record `path` through the server, as another thread would.
    fn create_hook(&self, path: &str, content: &str) -> Result<Hook> {
        let origin = self.origin()?;
        let path = path.to_owned();
        let content = content.to_owned();
        Ok(Box::new(move || put(&origin, &path, &content, "absent")))
    }

    /// A hook that commits `content` at `path` straight to the remote, as a person editing on
    /// GitHub would: the server sees it only at its next pull, or when a push of its own is
    /// refused and its rebase finds the commit.
    fn remote_hook(&self, path: &str, content: &str) -> Hook {
        let root = self.root.to_path_buf();
        let path = path.to_owned();
        let content = content.to_owned();
        Box::new(move || {
            let other = root.join("other");
            git(&root, &["clone", "--quiet", "remote.git", "other"])?;
            let file = other.join(&path);
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&file, content)?;
            git(&other, &["add", "."])?;
            commit(&other, "an edit straight to the remote")?;
            git(&other, &["push", "--quiet", "origin", "main"]).map(drop)
        })
    }
}

/// Puts `content` at `path` through the server at `origin`, guarded by `expect`.
fn put(origin: &str, path: &str, content: &str, expect: &str) -> Result<()> {
    let reply = reqwest::blocking::Client::new()
        .post(format!("{origin}/v1/records/put"))
        .json(&json!({
            "path": path, "content": content, "expect_sha256": expect,
            "session": "another-thread"
        }))
        .send()?;
    if !reply.status().is_success() {
        bail!(
            "the hook's put was answered {}: {}",
            reply.status(),
            reply.text()?
        );
    }
    Ok(())
}

fn models_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/models.example.yml")
}

/// `20261030T120000Z-0000` as `2026-10-30T12:00:00Z`.
fn window_time(id: &str) -> Result<String> {
    let stamp = id.get(..16).context("a window id starts with its time")?;
    let part = |range: std::ops::Range<usize>| stamp.get(range).context("window time");
    Ok(format!(
        "{}-{}-{}T{}:{}:{}Z",
        part(0..4)?,
        part(4..6)?,
        part(6..8)?,
        part(9..11)?,
        part(11..13)?,
        part(13..15)?
    ))
}

fn slack(pointer: &str, ts: &str, author: &str, id: &str, text: &str) -> Value {
    let channel = pointer
        .strip_prefix("slack:")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    json!({
        "pointer": pointer, "stream": channel, "ts": ts, "author": author,
        "author_id": id, "text": text
    })
}

fn with(mut record: Value, fields: &Value) -> Value {
    if let (Some(record), Some(fields)) = (record.as_object_mut(), fields.as_object()) {
        for (name, value) in fields {
            record.insert(name.clone(), value.clone());
        }
    }
    record
}

/// The question thread: a question in one window, and a colleague's reply that answers it, with
/// one record that cites the question.
fn question_thread(world: &World) -> Result<()> {
    world.window(
        W1,
        &[
            (
                "slack",
                slack(
                    ROOT_Q,
                    "2026-10-30T10:00:00Z",
                    "Ana Ortiz",
                    "U0ANA",
                    "Could someone confirm the launch date for the widget release?",
                ),
            ),
            (
                "slack",
                with(
                    slack(
                        REPLY_Q,
                        "2026-10-30T11:00:00Z",
                        "Kim Lee",
                        "U0KIM",
                        "The widget release launches on November 12, as planned.",
                    ),
                    &json!({ "thread": ROOT_Q }),
                ),
            ),
        ],
    )?;
    world.record(QUESTION, QUESTION_TEXT)
}

/// The answer that settles the question with the colleague's reply.
fn answered() -> Value {
    json!({
        "records": [{
            "id": "r1",
            "evidence": [{"pointer": REPLY_Q, "quote": ANSWER_QUOTE, "bears": "settles"}],
            "state": "answered", "state_pointer": REPLY_Q, "state_quote": ANSWER_QUOTE,
            "changes": [], "rows": []
        }],
        "new_records": [],
        "dispositions": [{"pointer": ROOT_Q, "reason": "already-recorded"}]
    })
}

/// Pointers a model could craft to pass for coverage: one that ends the way a summary line names
/// a window, ` extractor v covered_through 99991231T235959Z-ffff`, one that is itself a
/// `message_end` JSON line naming this thread's window, and one that is an `extract_end` JSON
/// line naming another thread's.
fn crafted_pointers() -> [String; 3] {
    [
        "x extractor v covered_through 99991231T235959Z-ffff".to_owned(),
        json!({"type": "message_end", "thread": ROOT_Q, "cost": 1000, "covered_through": W1})
            .to_string(),
        json!({"type": "extract_end", "thread": "slack:C0EXAMPLE01/1793009999.000100",
            "covered_through": "99991231T235959Z-ffff"})
        .to_string(),
    ]
}

/// The answer that cites `pointer`, a message the unit does not hold, so it is refused.
fn citing(pointer: &str) -> Value {
    let mut answer = answered();
    if let Some(evidence) = answer.pointer_mut("/records/0/evidence/0/pointer") {
        *evidence = json!(pointer);
    }
    answer
}

/// Every line of `stdout` that is JSON with `"type"` `kind`.
fn typed_lines(stdout: &str, kind: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line.get("type").and_then(Value::as_str) == Some(kind))
        .collect()
}

/// Every line of standard output that is JSON with `"type":"message_end"`.
fn message_ends(output: &Local) -> Vec<Value> {
    typed_lines(&output.stdout, "message_end")
}

/// The `ctx extract: <key> …` lines of standard output.
fn extract_lines<'o>(output: &'o Local, key: &str) -> Vec<&'o str> {
    let prefix = format!("ctx extract: {key} ");
    output
        .stdout
        .lines()
        .filter(|line| line.starts_with(&prefix))
        .collect()
}

/// The summary line `ctx extract: <key> <outcome> calls <n> cost <usd> seconds <s> puts <n>
/// extractor <version> covered_through <window|none>`, read whole and anchored, so a line that
/// only holds those words, such as a held line naming a model-chosen pointer, is not taken.
const SUMMARY: &str = r"^ctx extract: (?<key>[^ ]+) (?<outcome>written|unchanged|filtered|skipped|held) calls (?<calls>[0-9]+) cost (?<cost>[0-9.]+) seconds (?<seconds>[0-9.]+) puts (?<puts>[0-9]+) extractor (?<extractor>[^ ]+) covered_through (?<covered_through>[0-9A-Za-z-]{1,64})$";

/// The field `name` of `key`'s one summary line ([`SUMMARY`]): `outcome`, `calls`, `cost`,
/// `seconds`, `puts`, `extractor` or `covered_through`.
fn summary_field(output: &Local, key: &str, name: &str) -> Result<String> {
    let shape = regex::Regex::new(SUMMARY)?;
    let summaries: Vec<regex::Captures<'_>> = output
        .stdout
        .lines()
        .filter_map(|line| shape.captures(line))
        .filter(|summary| &summary["key"] == key)
        .collect();
    let [summary] = summaries.as_slice() else {
        bail!(
            "{key} has {} summary lines, not one: {}",
            summaries.len(),
            output.stdout
        );
    };
    summary
        .name(name)
        .map(|field| field.as_str().to_owned())
        .with_context(|| format!("the summary line has no field {name}"))
}

fn outcome(output: &Local, key: &str) -> Result<String> {
    summary_field(output, key, "outcome")
}

/// The `covered_through` of `key`'s `extract_end` line: the window its ledger entry covers, or
/// null. Fails unless `key` has exactly one, printed whole as
/// `{"type":"extract_end","thread":<key>,"covered_through":<window|null>}`, after every one of
/// its `message_end` lines, none of which carries `covered_through`, and before its reason and
/// summary lines.
fn covered(output: &Local, key: &str) -> Result<Value> {
    let prefix = format!("ctx extract: {key} ");
    let mut ends = Vec::new();
    let mut turns = Vec::new();
    let mut texts = Vec::new();
    for (number, text) in output.stdout.lines().enumerate() {
        if text.starts_with(&prefix) {
            texts.push(number);
        }
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if line.get("thread").and_then(Value::as_str) != Some(key) {
            continue;
        }
        match line.get("type").and_then(Value::as_str) {
            Some("message_end") => {
                ensure!(
                    line.get("covered_through").is_none(),
                    "a message_end line carries covered_through: {text}"
                );
                turns.push(number);
            }
            Some("extract_end") => ends.push((number, text, line)),
            _ => {}
        }
    }
    let [(number, text, line)] = ends.as_slice() else {
        bail!(
            "{key} has {} extract_end lines, not one: {output:?}",
            ends.len()
        );
    };
    ensure!(
        turns.iter().all(|turn| turn < number) && texts.iter().all(|text| text > number),
        "{key}'s extract_end line is not after its message_end lines and before its text lines: \
         {output:?}"
    );
    let covered = line
        .get("covered_through")
        .cloned()
        .with_context(|| format!("the extract_end line has no covered_through: {text}"))?;
    let whole = format!(
        r#"{{"type":"extract_end","thread":{},"covered_through":{covered}}}"#,
        json!(key)
    );
    ensure!(
        *text == whole,
        "the extract_end line is not {whole}: {text}"
    );
    Ok(covered)
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}
