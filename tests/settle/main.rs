//! `ctx settle`: closes an open commitment or question once every item it names is settled and the
//! model reads that they settle it, and marks a meeting whose date passed with no stored notes, by
//! the tree's `[settle]` table, through the server's routes.
//!
//! Each test serves a cloned fixture tree with `ctx serve` and runs `ctx settle` as a remote
//! client. The tree's context source is a stand-in that answers by subject, as the production
//! program does: an item for each subject it knows and nothing for one it does not. A proxy in
//! front of the server records what the pass asks for, and stands in for an older server or for
//! another writer where a test needs one. A stand-in model answers each call ([`Model`]).

#[path = "../support/mod.rs"]
mod support;

mod extract;
mod matter;
mod meetings;
mod newer;
mod pass;
mod raised;
mod records;
mod revisit;
mod subjects;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context as _, Result};
use serde_json::{json, Value};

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

/// [`EXTRACT`] with the zone a meeting with no event reads a transcript's day in.
const EXTRACT_PACIFIC: &str =
    "[meetings]\ntranscript_streams = [\"transcripts-example\"]\nzone = \"America/Los_Angeles\"\n";

/// The window the fixture's marker names: its window ended on 2026-11-20 at 08:00 UTC.
const MARKER_WINDOW: &str = "20261120T080000Z-0000";

/// The title the notes a meeting assistant writes carry.
const NOTES_TITLE: &str = "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini";

/// The sentence a meeting the pass marks gains, before its read date.
const UNCONFIRMED_LINE: &str = "Date passed; no source read shows it was held or cancelled.";

/// The model the passes name, one of `runner/models.example.yml`.
const MODEL: &str = "anthropic/example-model";

/// The address under which the stand-in context source gives each item's page.
const TRACKER: &str = "https://tracker.example/";

/// Another host the tracker answers on, whose pages the program answers with [`TRACKER`]'s.
const OLD_TRACKER: &str = "https://old-tracker.example/";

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

/// The stand-in context source's program, for jq: it answers each subject it is sent that
/// `$states` knows, by the item's `ref`, with that item, and nothing for any other subject, as the
/// production program answers no item for a target it cannot find, and in the order of the
/// subjects, as the production program does. A key, or the key's page under [`TRACKER`] with or
/// without a fragment, is the key's own item, whose own link is that page; so is a page under it,
/// such as a comment, as the production program reads an address with a path after the item's, and
/// so is each of these under [`OLD_TRACKER`], with the same own link.
/// An ask, as the pointer `tracker://<key>/ask/<id>` or as its page `<TRACKER><key>/asks/<id>`,
/// is the ask's item, `ref` the pointer, whose links are its page and its key's page, as the
/// production program gives an ask. `$closed` gives an item's `closed_at`, by its `ref`; a
/// settled GitHub item it does not name closed the moment the program runs. `$closing` gives an
/// item's `closing` and `closing_at`, by its `ref`, to a request that asks for them. `$carries`
/// adds links after an item's own, by its `ref`, as an issue lists the pull requests that deliver
/// it. `$activity` gives an item's `activity` to a request that names a `since`, and `$later` its
/// `later_changes` to one whose `later_of` names it, by its `ref`. Each item's `updated_at` is
/// `$updated`'s for its `ref`, or the moment the program runs. A GitHub item's address, in its
/// issue or its pull request form, is the item `<owner>/<repository>#<number>`, whose own link is
/// a pull request's page, or an issue's when the repository is `plans`, and whose `ref` in the
/// answer is `github:<owner>/<repository>#<number>`, as the production program names it.
const STUB_PROGRAM: &str = r##"
. as $request |
def ref_of:
  if startswith("https://github.com/") then
    (capture("^https://github.com/(?<repository>[^/]+/[^/]+)/(issues|pull)/(?<number>[0-9]+)") | "\(.repository)#\(.number)")
  else sub("#.*$"; "") | sub("^https://old-tracker[.]example/"; $tracker)
  | if startswith($tracker) then .[($tracker | length):]
      | if test("^[A-Z]+-[0-9]+/asks/") then
          (capture("^(?<key>[A-Z]+-[0-9]+)/asks/(?<id>.+)$") | "tracker://\(.key)/ask/\(.id)")
        elif test("^[A-Z]+-[0-9]+/") then capture("^(?<key>[A-Z]+-[0-9]+)/").key
        else . end
    else . end
  end;
def links_of:
  if startswith("tracker://") then
    (capture("^tracker://(?<key>[^/]+)/ask/(?<id>.+)$") | [$tracker + .key + "/asks/" + .id, $tracker + .key])
  elif test("^[^/]+/[^/]+#[0-9]+$") then
    (capture("^(?<repository>[^#]+)#(?<number>[0-9]+)$")
     | ["https://github.com/" + .repository + (if .repository | endswith("/plans") then "/issues/" else "/pull/" end) + .number])
  else [$tracker + .] end;
($request.later_of // [] | map(ref_of)) as $later_of |
{items: (reduce ([.subjects[] | ref_of | select($states[.] != null)
  | {ref: (if test("^[^/]+/[^/]+#[0-9]+$") then "github:" + . else . end),
     title: ("The work " + . + " tracks"), status: $states[.],
     updated_at: ($updated[.] // (now | todate)), links: (links_of + ($carries[.] // []))}
    + (if $closed[.] then {closed_at: $closed[.]}
       elif test("#[0-9]+$") and $states[.] != "open" then {closed_at: (now | todate)} else {} end)
    + (if $request.closing then $closing[.] // {} else {} end)
    + (if $request.since then {activity: ($activity[.] // [])} else {} end)
    + (. as $ref | if any($later_of[]; . == $ref) then {later_changes: ($later[$ref] // [])} else {} end)][]) as $item
  ([]; if any(.[]; .ref == $item.ref) then . else . + [$item] end))}
"##;

/// The stand-in context source's script: [`STUB_PROGRAM`] in `program`, run with each item's
/// status by `ref` in `states`, and what `extras` gives the items: their `updated_at`,
/// `closed_at`, closing words, carried links, activity and later changes. It keeps each request
/// ([`Fixture::program_runs`]), fails on those `extras.fails_when` holds for, and never answers
/// those `extras.hangs_when` holds for.
fn stub(program: &Path, states: &[(&str, &str)], extras: &Extras<'_>) -> String {
    let map = |pairs: &[(&str, &str)]| {
        Value::Object(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), json!(value)))
                .collect(),
        )
    };
    let said: serde_json::Map<String, Value> = extras
        .closing
        .iter()
        .map(|(key, at, text)| {
            (
                (*key).to_owned(),
                json!({"closing": text, "closing_at": at}),
            )
        })
        .collect();
    let mut extra_links = serde_json::Map::new();
    for (reference, link) in extras.carries {
        if let Value::Array(links) = extra_links
            .entry((*reference).to_owned())
            .or_insert_with(|| json!([]))
        {
            links.push(json!(link));
        }
    }
    let by_ref = |pairs: &[(&str, Value)]| {
        Value::Object(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    };
    format!(
        "#!/bin/sh\nset -e\nrequest=$(cat)\nprintf '%s\\n' \"$request\" >> '{}'\n\
         if printf '%s' \"$request\" | jq -e '{}' > /dev/null; then exit 1; fi\n\
         if printf '%s' \"$request\" | jq -e '{}' > /dev/null; then exec sleep 60; fi\n\
         printf '%s' \"$request\" | jq -c --arg tracker '{TRACKER}' --argjson states '{}' --argjson updated '{}' --argjson closed '{}' --argjson closing '{}' --argjson carries '{}' --argjson activity '{}' --argjson later '{}' -f '{}'\n",
        program.with_extension("runs").display(),
        extras.fails_when.unwrap_or("false"),
        extras.hangs_when.unwrap_or("false"),
        map(states),
        map(extras.updated),
        map(extras.closed),
        Value::Object(said),
        Value::Object(extra_links),
        by_ref(&extras.activity),
        by_ref(&extras.later),
        program.display()
    )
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
    /// The `updated_at` the context source gives an item, by its `ref`; the moment it runs for
    /// any other.
    updated: &'a [(&'a str, &'a str)],
    /// The `closed_at` the context source gives an item, by its `ref`; the moment it runs for any
    /// other settled GitHub item, and none for the rest.
    closed: &'a [(&'a str, &'a str)],
    /// What the context source says was written as an item closed, by its `ref`: the item's
    /// `closing_at`, then its `closing`.
    closing: &'a [(&'a str, &'a str, &'a str)],
    /// The links the context source gives an item after its own, by its `ref`.
    carries: &'a [(&'a str, &'a str)],
    /// Calendar events the store holds beside `stored`, of a calendar source the tree gains.
    calendar: Vec<Value>,
    /// The activity entries the context source gives an item to a read that names a `since`, by
    /// its `ref`, each a JSON array of the program's entries.
    activity: Vec<(&'a str, Value)>,
    /// The later changes the context source gives an item to a read that asks `later`, by its
    /// `ref`.
    later: Vec<(&'a str, Value)>,
    /// A jq condition on the request the context source's program gets: it fails when it holds.
    fails_when: Option<&'a str>,
    /// The same, but it gives no answer within the tree's `timeout_secs`, which is then
    /// [`HANG_SECONDS`].
    hangs_when: Option<&'a str>,
}

/// The seconds the context source's program has where a test makes it hang: enough for a run that
/// does not.
const HANG_SECONDS: u64 = 10;

/// The reason the stand-in model gives until a test sets another answer.
const REASON: &str = "The widget shipped with it.";

/// A loopback Messages API that answers every call with one answer, which a test may change, and
/// keeps each request's body. Until then it answers that the items settle the record.
struct Model {
    address: SocketAddr,
    answer: Arc<Mutex<(u16, Value)>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn start() -> Result<Self> {
        let answer = Arc::new(Mutex::new((200, Self::says(true, REASON))));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (given, kept) = (Arc::clone(&answer), Arc::clone(&requests));
        let address = fake_http::serve("the fake Messages API", move |request, body| {
            if request.path != "/v1/messages" {
                return Ok(Response::json(404, "{}"));
            }
            let sent: Value = serde_json::from_slice(body)?;
            let refusal = fake_http::messages_refusal(&sent);
            kept.lock().map_err(|_| anyhow!("poisoned"))?.push(sent);
            if let Some(refusal) = refusal {
                return Ok(refusal);
            }
            let (status, body) = given.lock().map_err(|_| anyhow!("poisoned"))?.clone();
            // An error answer asks to be sent again at once, so retries cost a test no time.
            Ok(Response::json(status, body.to_string()).header("Retry-After", "0"))
        })?;
        Ok(Self {
            address,
            answer,
            requests,
        })
    }

    /// The API's answer to the forced tool call: whether the items settle the record, and why.
    fn says(settled: bool, reason: &str) -> Value {
        json!({
            "type": "message", "role": "assistant", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "say_whether_settled",
                         "input": {"reason": reason, "settled": settled}}],
            "usage": {"input_tokens": 2000, "output_tokens": 60}
        })
    }

    /// Answers every later call with `status` and `body`.
    fn answer(&self, status: u16, body: Value) -> Result<()> {
        *self.answer.lock().map_err(|_| anyhow!("poisoned"))? = (status, body);
        Ok(())
    }

    /// The body of each call so far.
    fn requests(&self) -> Result<Vec<Value>> {
        Ok(self
            .requests
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .clone())
    }

    /// The user text of each call so far.
    fn asked(&self) -> Result<Vec<String>> {
        self.requests()?
            .iter()
            .map(|request| {
                request
                    .pointer("/messages/0/content/0/text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .context("a call has no user text")
            })
            .collect()
    }
}

/// A served fixture tree and the model its passes call. The server is dropped before the tree is
/// removed.
struct Fixture {
    server: Server,
    tree: FixtureTree,
    origin: String,
    model: Model,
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
        self.client(origin, &argv)
    }

    /// `ctx <argv>` as a remote client of `origin`, with the settings a model call needs.
    fn client(&self, origin: &str, argv: &[&str]) -> Result<Local> {
        self.client_in(origin, argv, &[])
    }

    /// [`Fixture::client`] with `settings` added to its environment.
    fn client_in(&self, origin: &str, argv: &[&str], settings: &[(&str, &str)]) -> Result<Local> {
        let key = self.root()?.join("model-key");
        std::fs::write(&key, "example-key")?;
        let models = Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/models.example.yml");
        let text = |path: &Path| path.to_str().map(str::to_owned).context("a path is UTF-8");
        let model = format!("http://{}", self.model.address);
        let (models, key) = (text(&models)?, text(&key)?);
        let standard = [
            ("CTX_SERVER", origin),
            ("CTX_MODEL_BASE_URL", model.as_str()),
            ("CTX_MODEL", MODEL),
            ("CTX_MODELS_FILE", models.as_str()),
            ("CTX_MODEL_KEY_FILE", key.as_str()),
            ("CTX_MODEL_TOKEN", ""),
            ("ANTHROPIC_API_KEY", ""),
        ];
        support::ctx_remote(
            self.root()?,
            &[&standard[..], settings].concat(),
            argv,
            None,
        )
    }

    /// A record's text and frontmatter, as the server shows them.
    fn show(&self, path: &str) -> Result<(String, Value)> {
        let shown = self.client(&self.origin, &["--json", "record", "show", path])?;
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

    /// The request of each run of the context source's program so far.
    fn program_runs(&self) -> Result<Vec<Value>> {
        let log = self.root()?.join("context-stub.runs");
        if !log.exists() {
            return Ok(Vec::new());
        }
        std::fs::read_to_string(log)?
            .lines()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    /// The commit the bare remote's `main` names.
    fn main(&self) -> Result<String> {
        git(&support::remote_of(&self.tree)?, &["rev-parse", "main"])
    }
}

/// A cloned fixture tree served with its local door: its records, each linked from one page;
/// a context source that answers `states` by subject ([`stub`]); `settle`, when given, as its
/// `[settle]` table; and `extras`.
fn fixture(
    label: &str,
    settle: Option<&str>,
    records: &[(&str, String)],
    states: &[(&str, &str)],
    extras: &Extras<'_>,
) -> Result<Fixture> {
    let tree = support::fixture_clone(label)?;
    let root = tree
        .parent()
        .context("the fixture has a root")?
        .to_path_buf();
    let program = root.join("context-stub");
    let jq_program = root.join("context-stub.jq");
    std::fs::write(&jq_program, STUB_PROGRAM)?;
    write_executable(&program, &stub(&jq_program, states, extras))?;
    let mut config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    // The key pattern takes an ask's pointer whole before a bare key, as a tree whose tracker
    // names asks by `<scheme>://<key>/ask/<id>` sets it, since a link prefix is a web address.
    write!(
        config,
        "\n[context_source]\ncommand = ['{}']\ncallers = ['ada@example.org']\n\
         key_pattern = 'tracker://ACME-[0-9]+/ask/[0-9a-f-]+|\\bACME-[0-9]+\\b'\nlink_prefixes = ['{TRACKER}', '{OLD_TRACKER}', 'https://github.com/']\n",
        program.display()
    )?;
    if extras.hangs_when.is_some() {
        writeln!(config, "timeout_secs = {HANG_SECONDS}")?;
    }
    if let Some(settle) = settle {
        config.push('\n');
        config.push_str(settle);
    }
    if !extras.calendar.is_empty() {
        config.push_str(
            "\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
        );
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
    if !extras.stored.is_empty() || !extras.calendar.is_empty() {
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
        let sourced = |source: &'static str| move |record: &Value| json!({"source": source, "record": record});
        for line in extras
            .stored
            .iter()
            .map(sourced("echo"))
            .chain(extras.calendar.iter().map(sourced("calendar")))
        {
            let _ = writeln!(lines, "{line}");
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
    if !extras.stored.is_empty() || !extras.calendar.is_empty() {
        let data = ctx_memory::config::DataDir::new(root.join("data"));
        let state = ctx_memory::config::StateDir::new(root.join("state/server-write"));
        // Loading the store reads every window of the share into it.
        ctx_memory::store::Store::load(&data, &state, &ctx_memory::store::Keep::everything())?;
    }
    let server = Server::start(&tree, &LOCAL_DOOR)?;
    let origin = format!("http://{}", server.local_address()?);
    Ok(Fixture {
        server,
        tree,
        origin,
        model: Model::start()?,
    })
}

/// A record the store holds: one message of `stream` titled `title`, saying `text`, written at
/// 2026-11-18 18:30 UTC.
fn stored_saying(pointer: &str, stream: &str, title: &str, text: &str) -> Value {
    stored_at(pointer, stream, title, text, "2026-11-18T18:30:00Z")
}

/// A record the store holds: one message of `stream` titled `title`, saying `text`, written at
/// `ts`.
fn stored_at(pointer: &str, stream: &str, title: &str, text: &str, ts: &str) -> Value {
    json!({
        "pointer": pointer,
        "stream": stream,
        "ts": ts,
        "author": "Meeting assistant",
        "title": title,
        "text": text,
    })
}

/// A record the store holds: one message of `stream` titled `title`.
fn stored(pointer: &str, stream: &str, title: &str) -> Value {
    stored_saying(pointer, stream, title, "What the weekly sync covered.")
}

/// The messages the meeting fixtures' store holds: an invitation, the notes a meeting assistant
/// wrote, three transcripts on the transcript stream, two of them naming the audio file they were
/// made from, one of those of an evening call in the Pacific zone, and another document; and, for
/// that evening call (an event from 00:30 to 01:30 UTC on 2026-11-18), notes titled during it and
/// hours before it, notes of a later evening, and transcripts recorded 30 and 90 minutes before it.
fn meeting_store() -> Vec<Value> {
    vec![
        stored("echo:INVITE/1", "C0EXAMPLE01", "Weekly sync"),
        stored("echo:NOTES/1", "C0EXAMPLE01", NOTES_TITLE),
        stored(
            "echo:TRANSCRIPT/1",
            "transcripts-example",
            "Weekly sync transcript",
        ),
        stored_saying(
            "echo:TRANSCRIPT/2",
            "transcripts-example",
            "Planning call transcript",
            "Transcribed from audio-20261117170000.mp3 after the call.",
        ),
        // 2026-11-17 at 16:32 in the Pacific zone, written two hours later.
        stored_at(
            "echo:TRANSCRIPT/3",
            "transcripts-example",
            "Evening review transcript",
            "Transcribed from audio-20261118003200.mp3 after the call.",
            "2026-11-18T02:10:00Z",
        ),
        stored("echo:DOC/1", "C0EXAMPLE01", "Quarterly plan"),
        // 16:40 PST on 2026-11-17 is 00:40 UTC on 2026-11-18, inside the evening call.
        stored(
            "echo:NOTES/3",
            "C0EXAMPLE01",
            "Evening review - 2026/11/17 16:40 PST - Notes by Gemini",
        ),
        // 10:00 PST on 2026-11-17 is 18:00 UTC that day, hours before the evening call.
        stored(
            "echo:NOTES/4",
            "C0EXAMPLE01",
            "Evening review - 2026/11/17 10:00 PST - Notes by Gemini",
        ),
        // 17:55 PST on 2026-11-18 is 01:55 UTC on 2026-11-19.
        stored_at(
            "echo:NOTES/5",
            "C0EXAMPLE01",
            "Weekly sync - 2026/11/18 17:55 PST - Notes by Gemini",
            "What the weekly sync covered.",
            "2026-11-19T02:30:00Z",
        ),
        stored_saying(
            "echo:TRANSCRIPT/4",
            "transcripts-example",
            "Evening review transcript, early start",
            "Transcribed from audio-20261118000000.mp3 after the call.",
        ),
        stored_saying(
            "echo:TRANSCRIPT/5",
            "transcripts-example",
            "Evening review transcript, earlier call",
            "Transcribed from audio-20261117230000.mp3 after the call.",
        ),
    ]
}

/// A Calendar event the store holds, as the calendar source stores it: on calendar `primary`,
/// its record's time its start, and its raw data Google's, with its end.
fn calendar_event(id: &str, title: &str, start: &str, end: &str) -> Value {
    json!({
        "pointer": format!("gcal:primary/{id}"),
        "stream": "primary",
        "ts": start,
        "author": "Ada Lovelace",
        "title": title,
        "text": format!("When: {start} to {end}"),
        "raw": {"id": id, "summary": title, "start": {"dateTime": start}, "end": {"dateTime": end}},
    })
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
            ..Extras::default()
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
/// and records the argv of each `/v1/command`, the path of each record put and the target of
/// each `/v1/context` read. `before` runs before a request goes on, and `after` may change its
/// answer.
struct Proxy {
    origin: String,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    puts: Arc<Mutex<Vec<String>>>,
    contexts: Arc<Mutex<Vec<String>>>,
}

type Before = Box<dyn Fn(&Recorded) -> Result<()> + Send + Sync>;
type After = Box<dyn Fn(&Recorded, Response) -> Result<Response> + Send + Sync>;

impl Proxy {
    fn start(target: SocketAddr, before: Before, after: After) -> Result<Self> {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let puts = Arc::new(Mutex::new(Vec::new()));
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let (seen_commands, seen_puts, seen_contexts) = (
            Arc::clone(&commands),
            Arc::clone(&puts),
            Arc::clone(&contexts),
        );
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .no_proxy()
            .build()?;
        let address = fake_http::serve("settle proxy", move |request, body| {
            if request.path == "/v1/command" {
                seen_commands
                    .lock()
                    .map_err(|_| anyhow!("the command log is poisoned"))?
                    .push(argv_of(request)?);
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
            if request.path == "/v1/context" {
                seen_contexts
                    .lock()
                    .map_err(|_| anyhow!("the context log is poisoned"))?
                    .push(request.target.clone());
            }
            before(request)?;
            let answer = forward(&http, target, request, body)?;
            after(request, answer)
        })?;
        Ok(Self {
            origin: format!("http://{address}"),
            commands,
            puts,
            contexts,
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

    /// The target of each `/v1/context` read so far, its query among it.
    fn contexts(&self) -> Result<Vec<String>> {
        Ok(self
            .contexts
            .lock()
            .map_err(|_| anyhow!("the context log is poisoned"))?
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

/// The argv of a `/v1/command` request.
fn argv_of(request: &Recorded) -> Result<Vec<String>> {
    serde_json::from_str::<Value>(&request.body)?
        .get("argv")
        .and_then(|argv| serde_json::from_value(argv.clone()).ok())
        .context("a command request names no argv")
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

/// Another writer's change to `path` on the server at `target`: `line` added to its body,
/// through the server's own write route, guarded by the hash it read.
fn another_writer(
    http: &reqwest::blocking::Client,
    target: SocketAddr,
    path: &str,
    line: &str,
) -> Result<()> {
    rewrite_record(http, target, path, |text| format!("{text}\n{line}\n"))
}

/// Another writer's change to `path` on the server at `target`: its text as `change` gives it,
/// through the server's own write route, guarded by the hash it read.
fn rewrite_record(
    http: &reqwest::blocking::Client,
    target: SocketAddr,
    path: &str,
    change: impl Fn(&str) -> String,
) -> Result<()> {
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
            "content": change(text),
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

impl Fixture {
    /// Another writer's change to `path`, as [`rewrite_record`] makes it.
    fn rewrite(&self, path: &str, change: impl Fn(&str) -> String) -> Result<()> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .no_proxy()
            .build()?;
        rewrite_record(&http, self.server.local_address()?, path, change)
    }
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
