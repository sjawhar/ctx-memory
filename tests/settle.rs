//! `ctx settle`: closes an open commitment or question once every item it names is settled, and
//! marks a meeting whose date passed with no stored notes, by the tree's `[settle]` table, through
//! the server's routes and with no model call.
//!
//! Each test serves a cloned fixture tree with `ctx serve` and runs `ctx settle` as a remote
//! client. The tree's context source is a stand-in that answers each record's items by the
//! record's path. A proxy in front of the server records what the pass asks for, and stands in
//! for an older server or for another writer where a test needs one.

mod support;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use support::fake_http::{self, Recorded, Response};
use support::{commit, git, write_executable, FixtureTree, Local, Server};

/// The caller the server's local door names, whom the fixture's `[context_source]` lets read a
/// record's context.
const CALLER: &str = "Ada Lovelace <ada@example.org>";

/// The local door of a server on one machine, which the client reaches with no identity.
const LOCAL_DOOR: [&str; 6] = [
    "--local-listen",
    "127.0.0.1:0",
    "--local-caller",
    CALLER,
    "--pull-interval",
    "3600",
];

/// The `[settle]` table of a tree that settles commitments and questions, as the plan gives it.
const SETTLE: &str = "[settle]\n\
    people = [\"Ada Lovelace\"]\n\
    commitment = { merged = \"completed\", done = \"completed\", closed = \"closed\", answered = \"completed\", resolved = \"closed\" }\n\
    question = { answered = \"answered\", done = \"answered\", merged = \"answered\", closed = \"closed\", resolved = \"closed\" }\n";

/// [`SETTLE`] with the meeting rule.
fn settle_with_meetings() -> String {
    format!("{SETTLE}meeting = {{ date_passed = \"unconfirmed\" }}\n")
}

/// The tree's transcript list: the one stream whose every message is a meeting transcript.
const EXTRACT: &str = "[meetings]\ntranscript_streams = [\"transcripts-example\"]\n";

/// The window the fixture's marker names: its window ended on 2026-11-20 at 08:00 UTC.
const MARKER_WINDOW: &str = "20261120T080000Z-0000";

/// The title the notes a meeting assistant writes carry.
const NOTES_TITLE: &str = "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini";

/// The sentence a meeting the pass marks gains, before its read date.
const UNCONFIRMED_LINE: &str = "Date passed; no source read shows it was held or cancelled.";

/// An open commitment that names `keys` in its body.
fn commitment(owner: &str, keys: &str) -> String {
    format!(
        "---\ntype: commitment\nstatus: open\nowner: {owner}\nwhat: Ship the widget.\ndue: 2026-12-01\n\
         quote: \"I will ship the widget.\"\nsource: \"the planning call, 2026-11-02\"\ntier: 3\n---\n\
         Tracked by {keys}.\n"
    )
}

/// An open question that waits on `waiting_on` and names `keys` in its body.
fn question(owner: &str, waiting_on: &str, keys: &str) -> String {
    format!(
        "---\ntype: question\nstatus: open\nowner: {owner}\nwaiting_on:\n  - {waiting_on}\n\
         question: Which widget ships first?\nquotes:\n  - quote: \"Which widget ships first?\"\n    \
         source: \"the planning call, 2026-11-02\"\n    tier: 3\n---\nAsked in {keys}.\n"
    )
}

/// An open decision that names `keys` in its body.
fn decision(keys: &str) -> String {
    format!(
        "---\ntype: decision\nstatus: open\ntitle: Ship the widget first\nquote: \"Ship the widget first.\"\n\
         source: \"the planning call, 2026-11-02\"\ntier: 3\n---\nDecided in {keys}.\n"
    )
}

/// A meeting of `status`, dated `date` when one is given, whose body cites `cites`. Its quote's
/// source is a person's account, which no write check reads, so the pointer is a citation of the
/// body alone, as `ctx open --threads` reads one.
fn meeting(status: &str, date: Option<&str>, cites: &str) -> String {
    let date = date.map_or_else(String::new, |date| format!("date: {date}\n"));
    format!(
        "---\ntype: meeting\nstatus: {status}\ntitle: Weekly sync\n{date}attendees:\n  - Ada Lovelace\n\
         quotes:\n  - quote: \"The weekly sync is on Wednesday.\"\n    source: \"Ada Lovelace's account\"\n    tier: 4\n---\n\
         The weekly sync, as {cites} records it.\n"
    )
}

/// The items the stand-in context source answers, as JSON: each `(ref, status)` with its web
/// address under `https://tracker.example/`.
fn items(states: &[(&str, &str)]) -> String {
    let items: Vec<Value> = states
        .iter()
        .map(|(reference, status)| {
            json!({
                "ref": reference,
                "title": format!("The work {reference} tracks"),
                "status": status,
                "links": [format!("https://tracker.example/{reference}")],
            })
        })
        .collect();
    Value::Array(items).to_string()
}

/// The stand-in context source: it answers each record its items by the record's path, and
/// every other scope none.
fn stub(answers: &[(&str, String)]) -> String {
    let mut script = "#!/bin/sh\nrequest=\"$(cat)\"\ncase \"$request\" in\n".to_owned();
    for (path, items) in answers {
        let _ = writeln!(
            script,
            "*'\"record:{path}\"'*) printf '%s' '{{\"items\":{items}}}' ;;"
        );
    }
    script.push_str("*) printf '%s' '{\"items\":[]}' ;;\nesac\n");
    script
}

/// What a fixture holds beside its records and its context source.
#[derive(Default)]
struct Extras<'a> {
    /// The tree's `extract.toml`.
    extract: Option<&'a str>,
    /// Records the store holds, in one window, each a stored record's JSON.
    stored: Vec<Value>,
    /// Whether the ingest marker names [`MARKER_WINDOW`].
    marker: bool,
}

/// A served fixture tree. The server is dropped before the tree is removed.
struct Fixture {
    server: Server,
    tree: FixtureTree,
    origin: String,
}

impl Fixture {
    fn root(&self) -> Result<&Path> {
        self.tree.parent().context("the fixture has a root")
    }

    /// `ctx settle <arguments>` as a remote client of the server.
    fn settle(&self, arguments: &[&str]) -> Result<Local> {
        self.settle_through(&self.origin, arguments)
    }

    /// `ctx settle <arguments>` as a remote client of `origin`.
    fn settle_through(&self, origin: &str, arguments: &[&str]) -> Result<Local> {
        let mut argv = vec!["settle"];
        argv.extend_from_slice(arguments);
        support::ctx_remote(self.root()?, &[("CTX_SERVER", origin)], &argv, None)
    }

    /// A record's text and frontmatter, as the server shows them.
    fn show(&self, path: &str) -> Result<(String, Value)> {
        let shown = support::ctx_remote(
            self.root()?,
            &[("CTX_SERVER", &self.origin)],
            &["--json", "record", "show", path],
            None,
        )?;
        ensure!(shown.exit_code == 0, "record show {path}: {}", shown.stdout);
        let answer: Value = serde_json::from_str(&shown.stdout)?;
        let text = answer
            .pointer("/data/text")
            .and_then(Value::as_str)
            .context("record show gave no text")?
            .to_owned();
        let frontmatter = answer
            .pointer("/data/frontmatter")
            .cloned()
            .context("record show gave no frontmatter")?;
        Ok((text, frontmatter))
    }

    /// A record's text, as the server shows it.
    fn text(&self, path: &str) -> Result<String> {
        Ok(self.show(path)?.0)
    }

    /// A record's status, as the server shows it.
    fn status(&self, path: &str) -> Result<String> {
        let (_, frontmatter) = self.show(path)?;
        frontmatter
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("{path} has no status: {frontmatter}"))
    }

    /// The commit the bare remote's `main` names.
    fn main(&self) -> Result<String> {
        git(&support::remote_of(&self.tree)?, &["rev-parse", "main"])
    }
}

/// A cloned fixture tree served with its local door: its records, each linked from one page;
/// a context source that answers `answers`; `settle`, when given, as its `[settle]` table; and
/// `extras`.
fn fixture(
    label: &str,
    settle: Option<&str>,
    records: &[(&str, String)],
    answers: &[(&str, String)],
    extras: &Extras<'_>,
) -> Result<Fixture> {
    let tree = support::fixture_clone(label)?;
    let root = tree
        .parent()
        .context("the fixture has a root")?
        .to_path_buf();
    let program = root.join("context-stub");
    write_executable(&program, &stub(answers))?;
    let mut config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    write!(
        config,
        "\n[context_source]\ncommand = ['{}']\ncallers = ['ada@example.org']\n\
         key_pattern = '\\bACME-[0-9]+\\b'\nlink_prefixes = ['https://tracker.example/']\n",
        program.display()
    )?;
    if let Some(settle) = settle {
        config.push('\n');
        config.push_str(settle);
    }
    std::fs::write(tree.join("ctx.toml"), config)?;
    let mut page = "---\ntype: index\n---\n# The records the pass reads\n\n".to_owned();
    for (path, text) in records {
        let file = tree.join(path);
        std::fs::create_dir_all(file.parent().context("a record has a folder")?)?;
        std::fs::write(&file, text)?;
        let _ = writeln!(page, "- [[{}]]", path.trim_end_matches(".md"));
    }
    std::fs::write(tree.join("settled.md"), page)?;
    if let Some(extract) = extras.extract {
        std::fs::write(tree.join("extract.toml"), extract)?;
    }
    if !extras.stored.is_empty() {
        let dir = root.join("data/windows").join(MARKER_WINDOW);
        std::fs::create_dir_all(&dir)?;
        let at = "2026-11-20T08:00:00Z";
        std::fs::write(
            dir.join("manifest.json"),
            json!({"version": 1, "window": MARKER_WINDOW, "generated_at": at, "window_end": at,
                   "sources": {}, "warnings": [], "exit_status": "ok"})
            .to_string(),
        )?;
        let mut lines = String::new();
        for record in &extras.stored {
            let _ = writeln!(lines, "{}", json!({"source": "echo", "record": record}));
        }
        std::fs::write(dir.join("records.jsonl"), lines)?;
        std::fs::write(dir.join("rendered.md"), "# window\n")?;
    }
    if extras.marker {
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            root.join("data/marker.json"),
            json!({"version": 1, "window": MARKER_WINDOW, "advanced_at": "2026-11-20T08:05:00Z",
                   "by": "fixture"})
            .to_string(),
        )?;
    }
    git(&tree, &["add", "."])?;
    commit(&tree, "the records the pass reads")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    if !extras.stored.is_empty() {
        let data = ctx_memory::config::DataDir::new(root.join("data"));
        let state = ctx_memory::config::StateDir::new(root.join("state/server-write"));
        // Loading the store reads every window of the share into it.
        ctx_memory::store::Store::load(&data, &state)?;
    }
    let server = Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    Ok(Fixture {
        server,
        tree,
        origin,
    })
}

/// A record the store holds: one message of `stream` titled `title`.
fn stored(pointer: &str, stream: &str, title: &str) -> Value {
    json!({
        "pointer": pointer,
        "stream": stream,
        "ts": "2026-11-18T18:30:00Z",
        "author": "Meeting assistant",
        "title": title,
        "text": "What the weekly sync covered.",
    })
}

/// The messages the meeting fixtures' store holds: an invitation, the notes a meeting assistant
/// wrote, a transcript on the transcript stream, and another document.
fn meeting_store() -> Vec<Value> {
    vec![
        stored("echo:INVITE/1", "C0EXAMPLE01", "Weekly sync"),
        stored("echo:NOTES/1", "C0EXAMPLE01", NOTES_TITLE),
        stored(
            "echo:TRANSCRIPT/1",
            "transcripts-example",
            "Weekly sync transcript",
        ),
        stored("echo:DOC/1", "C0EXAMPLE01", "Quarterly plan"),
    ]
}

/// A fixture of `meetings` with the meeting rule, the meeting store, the marker and `extract`.
fn meeting_fixture(
    label: &str,
    meetings: &[(&str, String)],
    extract: Option<&str>,
) -> Result<Fixture> {
    fixture(
        label,
        Some(&settle_with_meetings()),
        meetings,
        &[],
        &Extras {
            extract,
            stored: meeting_store(),
            marker: true,
        },
    )
}

/// Today's UTC date, as the pass writes its read date.
fn today() -> String {
    chrono::Utc::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// The one daily pass over every open record that most tests run.
const ALL: [&str; 3] = ["--daily", "--slice", "all"];

fn ran(run: &Local) -> String {
    format!(
        "exit {}\nstdout:\n{}\nstderr:\n{}",
        run.exit_code, run.stdout, run.stderr
    )
}

/// A proxy in front of a server's local door. It hands each request on and its answer back,
/// and records the argv of each `/v1/command` and the path of each record put. `before` runs
/// before a request goes on, and `after` may change its answer.
struct Proxy {
    origin: String,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    puts: Arc<Mutex<Vec<String>>>,
}

type Before = Box<dyn Fn(&Recorded) -> Result<()> + Send + Sync>;
type After = Box<dyn Fn(&Recorded, Response) -> Result<Response> + Send + Sync>;

impl Proxy {
    fn start(target: SocketAddr, before: Before, after: After) -> Result<Self> {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let puts = Arc::new(Mutex::new(Vec::new()));
        let (seen_commands, seen_puts) = (Arc::clone(&commands), Arc::clone(&puts));
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .no_proxy()
            .build()?;
        let address = fake_http::serve("settle proxy", move |request, body| {
            if request.path == "/v1/command" {
                let argv: Vec<String> = serde_json::from_slice::<Value>(body)?
                    .get("argv")
                    .and_then(|argv| serde_json::from_value(argv.clone()).ok())
                    .context("a command request names no argv")?;
                seen_commands
                    .lock()
                    .map_err(|_| anyhow!("the command log is poisoned"))?
                    .push(argv);
            }
            if request.path == "/v1/records/put" {
                let path = serde_json::from_slice::<Value>(body)?
                    .get("path")
                    .and_then(Value::as_str)
                    .context("a put names no path")?
                    .to_owned();
                seen_puts
                    .lock()
                    .map_err(|_| anyhow!("the put log is poisoned"))?
                    .push(path);
            }
            before(request)?;
            let answer = forward(&http, target, request, body)?;
            after(request, answer)
        })?;
        Ok(Self {
            origin: format!("http://{address}"),
            commands,
            puts,
        })
    }

    /// A proxy that changes nothing.
    fn plain(target: SocketAddr) -> Result<Self> {
        Self::start(
            target,
            Box::new(|_| Ok(())),
            Box::new(|_, answer| Ok(answer)),
        )
    }

    fn commands(&self) -> Result<Vec<Vec<String>>> {
        Ok(self
            .commands
            .lock()
            .map_err(|_| anyhow!("the command log is poisoned"))?
            .clone())
    }

    fn puts_of(&self, path: &str) -> Result<usize> {
        Ok(self
            .puts
            .lock()
            .map_err(|_| anyhow!("the put log is poisoned"))?
            .iter()
            .filter(|put| *put == path)
            .count())
    }
}

/// Hands `request` on to `target` and answers what it answered.
fn forward(
    http: &reqwest::blocking::Client,
    target: SocketAddr,
    request: &Recorded,
    body: &[u8],
) -> Result<Response> {
    let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
    let mut builder = http.request(method, format!("http://{target}{}", request.target));
    for (name, value) in &request.headers {
        if !matches!(
            name.as_str(),
            "host" | "content-length" | "connection" | "transfer-encoding"
        ) {
            builder = builder.header(name, value);
        }
    }
    let answer = builder.body(body.to_vec()).send()?;
    let status = answer.status().as_u16();
    let headers = answer
        .headers()
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "content-length" | "connection" | "transfer-encoding"
            )
        })
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    Ok(Response {
        status,
        headers,
        body: answer.bytes()?.to_vec(),
    })
}

/// Whether `argv` is the read `words`, whatever global flags come first.
fn asks(argv: &[String], words: &[&str]) -> bool {
    let start = argv
        .iter()
        .position(|word| !word.starts_with("--"))
        .unwrap_or(argv.len());
    argv.get(start..).is_some_and(|rest| {
        rest.len() >= words.len() && rest.iter().zip(words).all(|(a, b)| a == b)
    })
}

/// A commitment whose item merged becomes `completed`, with the line that says which item and
/// when, and the item's web address as a tier 3 source. Control: a commitment whose item is open
/// is not touched.
#[test]
fn a_commitment_whose_item_merged_becomes_completed_with_its_line() -> Result<()> {
    let fixture = fixture(
        "settle-merged",
        Some(SETTLE),
        &[
            (
                "commitments/merged.md",
                commitment("Ada Lovelace", "ACME-1"),
            ),
            (
                "commitments/still-open.md",
                commitment("Ada Lovelace", "ACME-7"),
            ),
        ],
        &[
            ("commitments/merged.md", items(&[("ACME-1", "merged")])),
            ("commitments/still-open.md", items(&[("ACME-7", "open")])),
        ],
        &Extras::default(),
    )?;
    let open_before = fixture.text("commitments/still-open.md")?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("commitments/merged.md")?;
    let open_after = fixture.text("commitments/still-open.md")?;
    let line = format!("Closed by state: ACME-1 is merged (read {})", today());

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/merged.md: ACME-1 merged\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.trim_end().ends_with(&line), "{text}");
    assert_eq!(
        frontmatter
            .get("quotes")
            .and_then(Value::as_array)
            .and_then(|quotes| quotes.last()),
        Some(&json!({"quote": line, "source": "https://tracker.example/ACME-1", "tier": 3})),
        "{frontmatter}"
    );
    assert_eq!(
        frontmatter.get("quote"),
        Some(&json!("I will ship the widget.")),
        "the record's own quote stays: {frontmatter}"
    );
    assert_eq!(open_after, open_before);
    Ok(())
}

/// A question whose ask was answered becomes `answered`.
#[test]
fn a_question_whose_ask_was_answered_becomes_answered() -> Result<()> {
    let fixture = fixture(
        "settle-answered",
        Some(SETTLE),
        &[(
            "questions/answered.md",
            question("Grace Hopper", "Ada Lovelace", "ACME-2"),
        )],
        &[("questions/answered.md", items(&[("ACME-2", "answered")]))],
        &Extras::default(),
    )?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("questions/answered.md")?;
    let line = format!("Closed by state: ACME-2 is answered (read {})", today());

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed questions/answered.md: ACME-2 answered\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("status"), Some(&json!("answered")));
    assert!(text.trim_end().ends_with(&line), "{text}");
    let quotes = frontmatter
        .get("quotes")
        .and_then(Value::as_array)
        .context("the question has no quotes")?;
    assert_eq!(quotes.len(), 2, "{frontmatter}");
    assert_eq!(
        quotes.last(),
        Some(&json!({"quote": line, "source": "https://tracker.example/ACME-2", "tier": 3}))
    );
    Ok(())
}

/// Without the meeting rule, the pass reads no meeting and changes none, whatever its date.
#[test]
fn a_meeting_is_not_touched_without_its_rule() -> Result<()> {
    let fixture = fixture(
        "settle-meeting-untouched",
        Some(SETTLE),
        &[(
            "meetings/past.md",
            meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
        )],
        &[],
        &Extras {
            stored: meeting_store(),
            marker: true,
            ..Extras::default()
        },
    )?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let before = fixture.text("meetings/past.md")?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let after = fixture.text("meetings/past.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert!(
        !proxy
            .commands()?
            .iter()
            .any(|argv| argv.iter().any(|word| word == "--kind")),
        "{:?}",
        proxy.commands()?
    );
    Ok(())
}

/// A record that names two items, one of them still open, stays open.
#[test]
fn a_record_with_one_item_still_open_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-two-items",
        Some(SETTLE),
        &[(
            "commitments/two.md",
            commitment("Ada Lovelace", "ACME-3 and ACME-4"),
        )],
        &[(
            "commitments/two.md",
            items(&[("ACME-3", "merged"), ("ACME-4", "open")]),
        )],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/two.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/two.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A record whose items are all settled closes, with one line for each item.
#[test]
fn a_record_whose_items_are_all_settled_closes_with_a_line_for_each() -> Result<()> {
    let fixture = fixture(
        "settle-both-items",
        Some(SETTLE),
        &[(
            "commitments/both.md",
            commitment("Ada Lovelace", "ACME-3 and ACME-4"),
        )],
        &[(
            "commitments/both.md",
            items(&[("ACME-3", "merged"), ("ACME-4", "done")]),
        )],
        &Extras::default(),
    )?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("commitments/both.md")?;
    let date = today();

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/both.md: ACME-3 merged, ACME-4 done\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(
        text.trim_end().ends_with(&format!(
            "Closed by state: ACME-3 is merged (read {date})\n\nClosed by state: ACME-4 is done (read {date})"
        )),
        "{text}"
    );
    Ok(())
}

/// A decision stays open: the table names no rule for its type.
#[test]
fn a_decision_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-decision",
        Some(SETTLE),
        &[("decisions/ship-first.md", decision("ACME-5"))],
        &[("decisions/ship-first.md", items(&[("ACME-5", "done")]))],
        &Extras::default(),
    )?;
    let before = fixture.text("decisions/ship-first.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("decisions/ship-first.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An item whose state the source does not know settles nothing, and the record is counted as
/// unreadable, with the item named.
#[test]
fn an_unknown_item_settles_nothing() -> Result<()> {
    let fixture = fixture(
        "settle-unknown",
        Some(SETTLE),
        &[(
            "commitments/unknown.md",
            commitment("Ada Lovelace", "ACME-6"),
        )],
        &[("commitments/unknown.md", items(&[("ACME-6", "unknown")]))],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/unknown.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/unknown.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .contains("settle: unreadable commitments/unknown.md: ACME-6 is unknown\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 1 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A record whose answer names no item is not touched.
#[test]
fn a_record_naming_no_item_is_not_touched() -> Result<()> {
    let fixture = fixture(
        "settle-no-item",
        Some(SETTLE),
        &[(
            "commitments/no-item.md",
            commitment("Ada Lovelace", "nothing"),
        )],
        &[],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/no-item.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/no-item.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A record another writer changes between the pass's read and its write is refused as
/// `stale_record`; the pass reads it again once and writes it then, keeping the other writer's
/// change.
#[test]
fn a_stale_record_is_read_again_once() -> Result<()> {
    let path = "commitments/raced.md";
    let fixture = fixture(
        "settle-stale",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[(path, items(&[("ACME-1", "merged")]))],
        &Extras::default(),
    )?;
    let target = fixture.server.local_address()?;
    let raced = Arc::new(Mutex::new(false));
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .no_proxy()
        .build()?;
    let before: Before = Box::new(move |request| {
        if request.path != "/v1/records/put" {
            return Ok(());
        }
        let mut once = raced.lock().map_err(|_| anyhow!("poisoned"))?;
        if *once {
            return Ok(());
        }
        *once = true;
        another_writer(&http, target, path)
    });
    let proxy = Proxy::start(target, before, Box::new(|_, answer| Ok(answer)))?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let (text, frontmatter) = fixture.show(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(proxy.puts_of(path)?, 2, "{}", ran(&run));
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.contains("Another writer's line."), "{text}");
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// Another writer's change to `path`: a line added to its body, through the server's own write
/// route, guarded by the hash it read.
fn another_writer(http: &reqwest::blocking::Client, target: SocketAddr, path: &str) -> Result<()> {
    let version = ctx_memory::protocol::VERSION.to_string();
    let shown: Value = http
        .post(format!("http://{target}/v1/command"))
        .header("X-Ctx-Protocol", &version)
        .json(&json!({"argv": ["--json", "record", "show", path]}))
        .send()?
        .json()?;
    let answer: Value = serde_json::from_str(
        shown
            .get("stdout")
            .and_then(Value::as_str)
            .context("record show printed nothing")?,
    )?;
    let text = answer
        .pointer("/data/text")
        .and_then(Value::as_str)
        .context("record show gave no text")?;
    let sha = answer
        .pointer("/data/sha256")
        .and_then(Value::as_str)
        .context("record show gave no sha256")?;
    let written = http
        .post(format!("http://{target}/v1/records/put"))
        .header("X-Ctx-Protocol", &version)
        .json(&json!({
            "path": path,
            "content": format!("{text}\nAnother writer's line.\n"),
            "expect_sha256": sha,
            "session": "another-writer",
        }))
        .send()?;
    ensure!(
        written.status().is_success(),
        "the other writer's put failed: {}",
        written.text()?
    );
    Ok(())
}

/// `--dry-run` says what the pass would do and writes nothing.
#[test]
fn a_dry_run_writes_nothing() -> Result<()> {
    let fixture = fixture(
        "settle-dry-run",
        Some(SETTLE),
        &[(
            "commitments/merged.md",
            commitment("Ada Lovelace", "ACME-1"),
        )],
        &[("commitments/merged.md", items(&[("ACME-1", "merged")]))],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/merged.md")?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&["--daily", "--slice", "all", "--dry-run"])?;
    let after = fixture.text("commitments/merged.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/merged.md: ACME-1 merged\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .contains("settle: dry run; nothing was written\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    assert_eq!(fixture.main()?, main_before);
    Ok(())
}

/// The slice of `path`: the first byte of its SHA-256, modulo 24.
fn slice_of(path: &str) -> u8 {
    sha2::Sha256::digest(path.as_bytes())
        .first()
        .map_or(0, |byte| byte % 24)
}

/// The 24 daily slices cover each open record exactly once: the record whose path's SHA-256
/// starts with a byte that is the slice, modulo 24.
#[test]
fn the_24_slices_cover_each_path_exactly_once() -> Result<()> {
    let paths: Vec<String> = (1..=30)
        .map(|n| format!("commitments/widget-{n:02}.md"))
        .collect();
    let records: Vec<(&str, String)> = paths
        .iter()
        .enumerate()
        .map(|(n, path)| {
            (
                path.as_str(),
                commitment("Ada Lovelace", &format!("ACME-{}", n + 100)),
            )
        })
        .collect();
    let answers: Vec<(&str, String)> = paths
        .iter()
        .enumerate()
        .map(|(n, path)| {
            (
                path.as_str(),
                items(&[(format!("ACME-{}", n + 100).as_str(), "merged")]),
            )
        })
        .collect();
    let fixture = fixture(
        "settle-slices",
        Some(SETTLE),
        &records,
        &answers,
        &Extras::default(),
    )?;
    let mut seen: Vec<(String, u8)> = Vec::new();
    for slice in 0..24_u8 {
        let run = fixture.settle(&["--daily", "--slice", &slice.to_string(), "--dry-run"])?;
        ensure!(run.exit_code == 0, "{}", ran(&run));
        for line in run.stdout.lines() {
            if let Some(rest) = line.strip_prefix("settle: closed ") {
                let (path, _) = rest
                    .split_once(": ")
                    .context("a closed line names a path")?;
                seen.push((path.to_owned(), slice));
            }
        }
    }
    seen.sort();
    let mut expected: Vec<(String, u8)> = paths
        .iter()
        .map(|path| (path.clone(), slice_of(path)))
        .collect();
    expected.sort();

    assert_eq!(seen, expected);
    Ok(())
}

/// A server whose rules answer has no `settle`, as one older than the pass answers, makes the
/// pass a no-op that says so and exits 0; so does a tree with no `[settle]` table.
#[test]
fn an_older_servers_rules_answer_makes_it_a_no_op() -> Result<()> {
    let path = "commitments/merged.md";
    let tabled = fixture(
        "settle-older-server",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[(path, items(&[("ACME-1", "merged")]))],
        &Extras::default(),
    )?;
    let older = Proxy::start(
        tabled.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|request, answer| {
            let body: Value = serde_json::from_slice(request.body.as_bytes())?;
            let rules = body
                .get("argv")
                .and_then(Value::as_array)
                .is_some_and(|argv| argv.iter().any(|word| word == "rules"));
            if request.path != "/v1/command" || !rules {
                return Ok(answer);
            }
            without_settle(answer)
        }),
    )?;
    let before = tabled.text(path)?;
    let run = tabled.settle_through(&older.origin, &ALL)?;
    let after = tabled.text(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);

    let untabled = fixture(
        "settle-no-table",
        None,
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[(path, items(&[("ACME-1", "merged")]))],
        &Extras::default(),
    )?;
    let before = untabled.text(path)?;
    let run = untabled.settle(&ALL)?;
    let after = untabled.text(path)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    Ok(())
}

/// The answer to a forwarded `rules` with no `settle` in its data, as an older server gives it.
fn without_settle(answer: Response) -> Result<Response> {
    let mut captured: Value = serde_json::from_slice(&answer.body)?;
    let stdout = captured
        .get("stdout")
        .and_then(Value::as_str)
        .context("the rules answer printed nothing")?;
    let mut envelope: Value = serde_json::from_str(stdout)?;
    if let Some(data) = envelope.get_mut("data").and_then(Value::as_object_mut) {
        data.remove("settle");
    }
    if let Some(object) = captured.as_object_mut() {
        object.insert("stdout".to_owned(), json!(format!("{envelope}\n")));
    }
    Ok(Response {
        body: captured.to_string().into_bytes(),
        ..answer
    })
}

/// `--hourly` takes the open records a person the table names owns or waits on, and no other.
#[test]
fn the_hourly_pass_takes_the_records_of_the_tables_people() -> Result<()> {
    let fixture = fixture(
        "settle-hourly",
        Some(SETTLE),
        &[
            ("commitments/ada.md", commitment("Ada Lovelace", "ACME-1")),
            (
                "questions/waits-on-ada.md",
                question("Grace Hopper", "Ada Lovelace", "ACME-2"),
            ),
            ("commitments/grace.md", commitment("Grace Hopper", "ACME-8")),
        ],
        &[
            ("commitments/ada.md", items(&[("ACME-1", "merged")])),
            (
                "questions/waits-on-ada.md",
                items(&[("ACME-2", "answered")]),
            ),
            ("commitments/grace.md", items(&[("ACME-8", "merged")])),
        ],
        &Extras::default(),
    )?;
    let hourly = fixture.settle(&["--hourly"])?;
    let ada = fixture.status("commitments/ada.md")?;
    let waits = fixture.status("questions/waits-on-ada.md")?;
    let grace_after_hourly = fixture.status("commitments/grace.md")?;
    let daily = fixture.settle(&ALL)?;
    let grace_after_daily = fixture.status("commitments/grace.md")?;

    assert_eq!(hourly.exit_code, 0, "{}", ran(&hourly));
    assert_eq!(ada, "completed");
    assert_eq!(waits, "answered");
    assert_eq!(grace_after_hourly, "open", "{}", ran(&hourly));
    assert!(
        hourly
            .stdout
            .ends_with("settle: 2 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&hourly)
    );
    assert_eq!(daily.exit_code, 0, "{}", ran(&daily));
    assert_eq!(grace_after_daily, "completed");
    Ok(())
}

/// The daily pass reads the meetings through `ctx open --kind meeting --threads` and the clock
/// through `ctx marker show`; a meeting still `open` or `scheduled` that is dated before the day
/// of the marker's window end, and none of whose cited threads holds stored notes, becomes
/// `unconfirmed` with the ingest skill's sentence and the read date.
#[test]
fn a_past_meeting_with_no_stored_notes_becomes_unconfirmed() -> Result<()> {
    let fixture = meeting_fixture(
        "settle-meeting-no-notes",
        &[
            (
                "meetings/no-notes.md",
                meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
            ),
            (
                "meetings/scheduled.md",
                meeting("scheduled", Some("2026-11-19"), "echo:INVITE/1"),
            ),
        ],
        Some(EXTRACT),
    )?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let line = format!("{UNCONFIRMED_LINE} (read {})", today());
    let commands = proxy.commands()?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    for (path, date) in [
        ("meetings/no-notes.md", "2026-11-18"),
        ("meetings/scheduled.md", "2026-11-19"),
    ] {
        let (text, frontmatter) = fixture.show(path)?;
        assert_eq!(
            frontmatter.get("status"),
            Some(&json!("unconfirmed")),
            "{path}"
        );
        assert!(text.trim_end().ends_with(&line), "{text}");
        assert!(
            run.stdout
                .contains(&format!("settle: unconfirmed {path}: date {date} passed\n")),
            "{}",
            ran(&run)
        );
    }
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 2 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert!(
        commands
            .iter()
            .any(|argv| asks(argv, &["open", "--kind", "meeting", "--threads"])),
        "{commands:?}"
    );
    assert!(
        commands.iter().any(|argv| asks(argv, &["marker", "show"])),
        "{commands:?}"
    );
    Ok(())
}

/// A past meeting that cites the stored notes of a meeting assistant, by their title, stays as
/// it is and counts as left.
#[test]
fn a_past_meeting_citing_stored_notes_stays_and_counts_as_left() -> Result<()> {
    let path = "meetings/with-notes.md";
    let fixture = meeting_fixture(
        "settle-meeting-notes",
        &[(path, meeting("open", Some("2026-11-18"), "echo:NOTES/1"))],
        Some(EXTRACT),
    )?;
    let before = fixture.text(path)?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A past meeting that cites a message of a stream the tree's transcript list names stays as it
/// is and counts as left. Control: with no transcript list, the same meeting becomes
/// `unconfirmed`, so the list is read from the tree's `extract.toml`.
#[test]
fn a_past_meeting_citing_a_transcript_stays_and_counts_as_left() -> Result<()> {
    let path = "meetings/with-transcript.md";
    let record = meeting("open", Some("2026-11-18"), "echo:TRANSCRIPT/1");
    let listed = meeting_fixture(
        "settle-meeting-transcript",
        &[(path, record.clone())],
        Some(EXTRACT),
    )?;
    let before = listed.text(path)?;
    let run = listed.settle(&ALL)?;
    let after = listed.text(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );

    let unlisted = meeting_fixture(
        "settle-meeting-transcript-unlisted",
        &[(path, record)],
        None,
    )?;
    let run = unlisted.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(unlisted.status(path)?, "unconfirmed", "{}", ran(&run));
    Ok(())
}

/// A past meeting that cites a stored document that is not notes becomes `unconfirmed`.
#[test]
fn a_past_meeting_citing_a_document_that_is_not_notes_becomes_unconfirmed() -> Result<()> {
    let path = "meetings/other-document.md";
    let fixture = meeting_fixture(
        "settle-meeting-document",
        &[(path, meeting("open", Some("2026-11-18"), "echo:DOC/1"))],
        Some(EXTRACT),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "unconfirmed", "{}", ran(&run));
    Ok(())
}

/// A past meeting that cites notes the store does not hold, though its own quote gives their
/// title, becomes `unconfirmed`: only stored messages count.
#[test]
fn a_past_meeting_citing_notes_the_store_does_not_hold_becomes_unconfirmed() -> Result<()> {
    let path = "meetings/notes-not-stored.md";
    let record = meeting("open", Some("2026-11-18"), "echo:NOTES/2")
        .replace("The weekly sync is on Wednesday.", NOTES_TITLE);
    let fixture = meeting_fixture(
        "settle-meeting-unstored-notes",
        &[(path, record)],
        Some(EXTRACT),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "unconfirmed", "{}", ran(&run));
    Ok(())
}

/// A malformed `extract.toml` stops the pass before it writes anything, naming the file: no
/// meeting is marked, and no commitment closes either.
#[test]
fn a_malformed_extract_toml_stops_the_pass_naming_the_file() -> Result<()> {
    let fixture = fixture(
        "settle-malformed-extract",
        Some(&settle_with_meetings()),
        &[
            (
                "meetings/no-notes.md",
                meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
            ),
            (
                "commitments/merged.md",
                commitment("Ada Lovelace", "ACME-1"),
            ),
        ],
        &[("commitments/merged.md", items(&[("ACME-1", "merged")]))],
        &Extras {
            extract: Some("[meetings\ntranscript_streams = [\"transcripts-example\"]\n"),
            stored: meeting_store(),
            marker: true,
        },
    )?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&ALL)?;

    assert_ne!(run.exit_code, 0, "{}", ran(&run));
    assert!(run.stderr.contains("extract.toml"), "{}", ran(&run));
    assert_eq!(fixture.status("meetings/no-notes.md")?, "open");
    assert_eq!(fixture.status("commitments/merged.md")?, "open");
    assert_eq!(fixture.main()?, main_before);
    Ok(())
}

/// A meeting dated on or after the day of the marker's window end stays as it is: the day the
/// ingest has read through has not passed it yet.
#[test]
fn a_meeting_on_or_after_the_markers_day_stays() -> Result<()> {
    let fixture = meeting_fixture(
        "settle-meeting-marker-day",
        &[
            (
                "meetings/on-the-day.md",
                meeting("open", Some("2026-11-20"), "echo:INVITE/1"),
            ),
            (
                "meetings/after.md",
                meeting("scheduled", Some("2026-11-25"), "echo:INVITE/1"),
            ),
        ],
        Some(EXTRACT),
    )?;
    let on_the_day = fixture.text("meetings/on-the-day.md")?;
    let after = fixture.text("meetings/after.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("meetings/on-the-day.md")?, on_the_day);
    assert_eq!(fixture.text("meetings/after.md")?, after);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 2 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A meeting with no date is never marked, and counts as unreadable.
#[test]
fn a_meeting_with_no_date_stays_and_counts_as_unreadable() -> Result<()> {
    let path = "meetings/undated.md";
    let fixture = meeting_fixture(
        "settle-meeting-undated",
        &[(path, meeting("open", None, "echo:INVITE/1"))],
        Some(EXTRACT),
    )?;
    let before = fixture.text(path)?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text(path)?, before);
    assert!(
        run.stdout
            .contains("settle: unreadable meetings/undated.md: it names no date\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 1 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// The meetings of every case above: no run sets one `closed` or `held`, and no run reads
/// `ctx open --overdue`, which reads `revisit_by`, not a meeting's date.
#[test]
fn no_run_sets_a_meeting_closed_or_held_or_reads_overdue() -> Result<()> {
    let meetings = [
        (
            "meetings/no-notes.md",
            meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
        ),
        (
            "meetings/scheduled.md",
            meeting("scheduled", Some("2026-11-18"), "echo:INVITE/1"),
        ),
        (
            "meetings/with-notes.md",
            meeting("open", Some("2026-11-18"), "echo:NOTES/1"),
        ),
        (
            "meetings/with-transcript.md",
            meeting("open", Some("2026-11-18"), "echo:TRANSCRIPT/1"),
        ),
        (
            "meetings/on-the-day.md",
            meeting("open", Some("2026-11-20"), "echo:INVITE/1"),
        ),
        (
            "meetings/undated.md",
            meeting("open", None, "echo:INVITE/1"),
        ),
        (
            "meetings/held.md",
            meeting("held", Some("2026-11-18"), "echo:INVITE/1"),
        ),
    ];
    let fixture = meeting_fixture("settle-meeting-all", &meetings, Some(EXTRACT))?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let first = fixture.settle_through(&proxy.origin, &ALL)?;
    let second = fixture.settle_through(&proxy.origin, &ALL)?;
    let commands = proxy.commands()?;

    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    assert_eq!(second.exit_code, 0, "{}", ran(&second));
    for (path, _) in &meetings {
        let status = fixture.status(path)?;
        assert!(
            ["open", "scheduled", "unconfirmed"].contains(&status.as_str())
                || (*path == "meetings/held.md" && status == "held"),
            "{path} is {status}"
        );
    }
    assert!(
        !commands
            .iter()
            .any(|argv| argv.iter().any(|word| word == "--overdue")),
        "{commands:?}"
    );
    assert!(
        second
            .stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 3 left, 1 unreadable\n"),
        "an unconfirmed meeting is not listed again: {}",
        ran(&second)
    );
    Ok(())
}

/// Control: against a server of protocol 3, which has no `ctx open --kind` read, the meeting
/// tests above fail. The pass stops before it writes anything, naming the protocol the meeting
/// rule needs, and the meeting stays `open`.
#[test]
fn against_a_protocol_3_server_the_meeting_rule_reads_nothing() -> Result<()> {
    let path = "meetings/no-notes.md";
    let fixture = meeting_fixture(
        "settle-meeting-protocol-3",
        &[(path, meeting("open", Some("2026-11-18"), "echo:INVITE/1"))],
        Some(EXTRACT),
    )?;
    let older = Proxy::start(
        fixture.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|_, mut answer| {
            answer
                .headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("x-ctx-protocol"));
            answer
                .headers
                .push(("X-Ctx-Protocol".to_owned(), "3".to_owned()));
            Ok(answer)
        }),
    )?;
    let main_before = fixture.main()?;
    let run = fixture.settle_through(&older.origin, &ALL)?;

    assert_ne!(run.exit_code, 0, "{}", ran(&run));
    assert!(run.stderr.contains("protocol 3"), "{}", ran(&run));
    assert!(run.stderr.contains("open --kind"), "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "open");
    assert_eq!(fixture.main()?, main_before);
    assert!(
        !older
            .commands()?
            .iter()
            .any(|argv| argv.iter().any(|word| word == "--kind")),
        "{:?}",
        older.commands()?
    );
    Ok(())
}

/// `ctx settle` reads and writes through a server: with none configured it says so and writes
/// nothing.
#[test]
fn settle_needs_a_server() -> Result<()> {
    let tree = support::fixture_tree("settle-no-server")?;
    let run = support::ctx_local(&tree, &["settle", "--hourly"])?;
    assert_ne!(run.exit_code, 0, "{}", ran(&run));
    assert!(run.stderr.contains("CTX_SERVER"), "{}", ran(&run));
    Ok(())
}
