//! `ctx extract`: one thread's unit, one model call, the answer checked, and the thread's records
//! written in one stamped change. Each test runs a real server on a tree whose windows it writes
//! itself, and a fake Messages API that answers fixed `submit_verdicts` calls and counts what it
//! was asked; no test calls a model.

mod support;

#[path = "extract/causes.rs"]
mod causes;
#[path = "extract/flow.rs"]
mod flow;
#[path = "extract/runner.rs"]
mod runner;
#[path = "extract/writes.rs"]
mod writes;

use std::collections::VecDeque;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context as _, Result};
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

/// A loopback Messages API: it answers each call with the next queued answer (the last one
/// repeats), runs the hook queued for that call first, and keeps every request body.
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
                state.requests.push((request.clone(), sent));
                let served = state.requests.len();
                let answer = state
                    .answers
                    .get(served - 1)
                    .or_else(|| state.answers.last())
                    .cloned()
                    .unwrap_or((500, json!({"type": "error"})));
                (state.hooks.pop_front().flatten(), answer)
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

/// The Messages API's answer to a forced tool call, with fixed usage.
fn tool_answer(input: &Value, stop_reason: &str) -> Value {
    json!({
        "id": "msg_fixture", "type": "message", "role": "assistant", "model": "example-model",
        "content": [{"type": "tool_use", "id": "toolu_fixture", "name": "submit_verdicts", "input": input}],
        "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 19900, "cache_read_input_tokens": 8800,
                  "cache_creation_input_tokens": 0, "output_tokens": 1500}
    })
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

    /// Runs `ctx extract` as [`World::extract`] does, against the server at `origin`, with
    /// `environment` added.
    fn extract_at(
        &self,
        origin: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> Result<Local> {
        let model = self.model.url();
        let key = self.root.join("model-key");
        let key = key.to_str().context("the key path is UTF-8")?;
        let models = models_file();
        let models = models.to_str().context("the model file path is UTF-8")?;
        let mut argv = vec!["extract"];
        argv.extend_from_slice(arguments);
        let mut all = vec![
            ("CTX_SERVER", origin),
            ("CTX_MODEL_BASE_URL", model.as_str()),
            ("CTX_MODEL", MODEL),
            ("CTX_MODELS_FILE", models),
            ("CTX_MODEL_KEY_FILE", key),
        ];
        all.extend_from_slice(environment);
        ctx_remote(&self.root, &all, &argv, None)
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

/// Every line of standard output that is JSON with `"type":"message_end"`.
fn message_ends(output: &Local) -> Vec<Value> {
    output
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line.get("type").and_then(Value::as_str) == Some("message_end"))
        .collect()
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

/// The `covered_through` of each of `key`'s `message_end` lines, in order. Every line carries
/// the field: a window, or null.
fn covered_fields(output: &Local, key: &str) -> Result<Vec<Value>> {
    message_ends(output)
        .iter()
        .filter(|line| line.get("thread").and_then(Value::as_str) == Some(key))
        .map(|line| {
            line.get("covered_through")
                .cloned()
                .with_context(|| format!("a message_end line has no covered_through: {line}"))
        })
        .collect()
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}
