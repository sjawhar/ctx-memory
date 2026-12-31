//! `GET /v1/context?scopes=<path>`: one run of the context source's program answers a record's
//! tracked, record and raised reads, each as its own read answers it, or gives none where the
//! run cannot show what that read would answer.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::support::{self, commit, git, write_executable, Reply, Server};
use super::{scoped_fixture, CYCLE};

/// A stand-in for the context source's program, for jq: for each subject it is sent, the item
/// `$items` gives it, in the subjects' order and each item once, with `closing`, `activity` and
/// `later_changes` only for a request that asks for them, as the production program answers.
const PROGRAM: &str = r"
. as $request |
[($request.later_of // [])[] | $items[.].ref // empty] as $later |
{items: (reduce (.subjects[] | $items[.] // empty
    | if $request.closing then . else del(.closing, .closing_at) end
    | if $request.since then . else del(.activity, .activity_omitted) end
    | .ref as $ref | if any($later[]; . == $ref) then . else del(.later_changes, .later_omitted) end
  ) as $item ([]; if any(.[]; .ref == $item.ref) then . else . + [$item] end))}
| . + $extra
";

/// A served tree of records and the program its context source runs.
struct Scoped {
    tree: support::FixtureTree,
    server: Server,
}

impl Scoped {
    /// Serves [`scoped_fixture`]'s tree with `records`, each a path and its text, and the tracker's
    /// addresses among the subjects.
    fn start(label: &str, records: &[(&str, &str)]) -> Result<Self> {
        let (tree, _) = scoped_fixture(label)?;
        let config = std::fs::read_to_string(tree.join("ctx.toml"))?.replace(
            "link_prefixes = ['https://github.com/']",
            "link_prefixes = ['https://github.com/', 'https://tracker.example/']",
        );
        std::fs::write(tree.join("ctx.toml"), config)?;
        for (path, text) in records {
            std::fs::write(tree.join(path), text)?;
        }
        git(&tree, &["add", "."])?;
        commit(&tree, "the records whose reads are compared")?;
        git(&tree, &["push", "--quiet", "origin", "main"])?;
        let server = Server::start(&tree, &[])?;
        Ok(Self { tree, server })
    }

    fn root(&self) -> Result<&Path> {
        self.tree.parent().context("the fixture has a root")
    }

    /// The file the program adds one line to in each run.
    fn log(&self) -> Result<PathBuf> {
        Ok(self.root()?.join("context-runs"))
    }

    /// Makes `script`, a shell script that finds its request in `$request`, the program.
    fn program(&self, script: &str) -> Result<()> {
        write_executable(
            &self.root()?.join("context-stub"),
            &format!(
                "#!/bin/sh\nrequest=$(cat)\nprintf '%s\\n' \"$request\" >> '{}'\n{script}\n",
                self.log()?.display()
            ),
        )
    }

    /// Makes the program answer the items of `items`, by subject, and the fields of `extra`.
    fn answers(&self, items: &Value, extra: &Value) -> Result<()> {
        let (program, given) = (
            self.root()?.join("program.jq"),
            self.root()?.join("items.json"),
        );
        std::fs::write(&program, PROGRAM)?;
        std::fs::write(&given, json!({"items": items, "extra": extra}).to_string())?;
        self.program(&format!(
            "printf '%s' \"$request\" | jq -c --slurpfile given '{}' '$given[0].items as $items | $given[0].extra as $extra | '\"$(cat '{}')\"",
            given.display(),
            program.display()
        ))
    }

    fn get(&self, query: &str) -> Result<Reply> {
        self.server.get(
            self.server.tailnet_address()?,
            &format!("/v1/context?{query}"),
            &[("Tailscale-User-Login", CYCLE)],
        )
    }

    /// The program's requests while `read` runs, and what `read` gives.
    fn runs<T>(&self, read: impl FnOnce() -> Result<T>) -> Result<(T, Vec<Value>)> {
        let log = self.log()?;
        if log.exists() {
            std::fs::remove_file(&log)?;
        }
        let given = read()?;
        let runs = if log.exists() {
            std::fs::read_to_string(&log)?
                .lines()
                .map(|line| Ok(serde_json::from_str(line)?))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        Ok((given, runs))
    }

    /// The scopes of `path` that the one read answers, in the order tracked, record, raised, each
    /// checked to be what its own read answers, field by field. `asks` is the rest of the query.
    fn compared(&self, path: &str, asks: &str) -> Result<Vec<&'static str>> {
        let name = path.replace('/', "%2F");
        let (given, runs) = self.runs(|| {
            let given = self.get(&format!("scopes={name}{asks}"))?;
            ensure!(given.status == 200, "{}", given.body);
            Ok(given.body)
        })?;
        ensure!(runs.len() <= 1, "one read ran the program again: {runs:?}");
        let plain = asks.replace("&later=true", "");
        let mut answered = Vec::new();
        for scope in ["tracked", "record", "raised"] {
            // Only the record read asks for later changes.
            let asks = if scope == "record" { asks } else { &plain };
            let apart = self.get(&format!("{scope}={name}{asks}"))?;
            ensure!(apart.status == 200, "{}", apart.body);
            let together = given.get(scope).with_context(|| format!("no {scope}"))?;
            if !together.is_null() {
                assert_eq!(together, &apart.body, "{path}{asks}: the {scope} read");
                answered.push(scope);
            }
        }
        Ok(answered)
    }
}

const ALL: [&str; 3] = ["tracked", "record", "raised"];

/// The source every record of these tests cites: a message on `example-org/widgets#42`, in a
/// thread whose one message a person wrote also names `ACME-7`.
const SOURCE: &str = "github:example-org/widgets#42/comment/1";

/// A decision raised on [`SOURCE`], its body `body`.
fn raised_on_the_issue(body: &str) -> String {
    format!("---\ntype: decision\nstatus: decided\nsource: {SOURCE}\n---\n{body}\n")
}

/// The item `reference` at `own`, with everything a request may ask of it.
fn item(reference: &str, own: &str) -> Value {
    let entry = |minute: u32| {
        json!({"at": format!("2026-11-02T00:{minute:02}:00Z"), "author": "example-person",
               "author_type": "User", "text": format!("Comment {minute} on {reference}.")})
    };
    json!({
        "ref": reference, "title": format!("The work of {reference}"), "status": "closed",
        "updated_at": "2026-11-03T00:00:00Z", "closed_at": "2026-11-03T00:00:00Z",
        "closing": format!("{reference} is done."), "closing_at": "2026-11-03T00:00:00Z",
        "links": [own], "activity": [entry(1), entry(2)],
        "later_changes": [{"ref": "github:example-org/widgets#50", "title": "A later change",
                           "merged_at": "2026-12-01T00:00:00Z",
                           "link": "https://github.com/example-org/widgets/pull/50"}]
    })
}

const ISSUE: &str = "https://github.com/example-org/widgets/issues/42";

/// The items of the fixture's subjects: the issue a record is raised on, an item its text names
/// by key and by address, and the item only the thread it cites names.
fn known() -> Value {
    json!({
        ISSUE: item("github:example-org/widgets#42", ISSUE),
        "ACME-1": item("ACME-1", "https://tracker.example/ACME-1"),
        "https://tracker.example/ACME-1#comment-2": item("ACME-1", "https://tracker.example/ACME-1"),
        "ACME-2": item("ACME-2", "https://tracker.example/ACME-2"),
        "ACME-7": item("ACME-7", "https://tracker.example/ACME-7"),
    })
}

/// `known` with `value` as the item of `subject`.
fn with(mut known: Value, subject: &str, value: Value) -> Value {
    if let Some(items) = known.as_object_mut() {
        items.insert(subject.to_owned(), value);
    }
    known
}

const SINCE: &str = "&since=2026-11-01T00%3A00%3A00Z";

/// The records whose three reads are compared: one whose reads name the same items and items of
/// their own, one that tracks nothing, one whose source is no GitHub item, and one that names no
/// item at all.
fn compared_records(label: &str) -> Result<Scoped> {
    let overlapping = raised_on_the_issue(
        "Tracked by ACME-1, https://tracker.example/ACME-1#comment-2 and ACME-2.",
    );
    let nothing = raised_on_the_issue("It tracks no item.");
    let unsourced = |body: &str| {
        format!("---\ntype: decision\nstatus: decided\nsource: the planning call\n---\n{body}\n")
    };
    Scoped::start(
        label,
        &[
            (OVERLAPPING, &overlapping),
            ("decisions/nothing.md", &nothing),
            (
                "decisions/unsourced.md",
                &unsourced("Tracked by ACME-2 and ACME-1."),
            ),
            (SUBJECTLESS, &unsourced("It names no item.")),
        ],
    )
}

const OVERLAPPING: &str = "decisions/overlapping.md";
const SUBJECTLESS: &str = "decisions/subjectless.md";

impl Scoped {
    /// Checks the one read of each of [`compared_records`]' records against their own reads,
    /// asked plainly, with the later changes, and with the activity after a time. The one read
    /// of a record asked so gives the scopes `answered` names.
    fn every(&self, what: &str, answered: fn(&str, &str) -> &'static [&'static str]) -> Result<()> {
        for path in [
            OVERLAPPING,
            "decisions/nothing.md",
            "decisions/unsourced.md",
            SUBJECTLESS,
        ] {
            for asks in ["", "&later=true", SINCE] {
                assert_eq!(
                    self.compared(path, asks)?,
                    answered(path, asks),
                    "{what}: {path} with {asks:?}"
                );
            }
        }
        Ok(())
    }
}

/// One run answers the three reads of a record, each as its own read does, when each item is
/// known, and at each scope's own `max_subjects`. When the program leaves an item out as
/// excluded, the scope that names it beside others is left to its own read.
#[test]
fn one_read_answers_each_scope_as_its_own_read_does() -> Result<()> {
    let scoped = compared_records("context-one-read")?;
    scoped.answers(&known(), &json!({}))?;
    scoped.every("each item is known", |_, _| &ALL)?;
    for max in 0..=5 {
        for path in [OVERLAPPING, "decisions/unsourced.md"] {
            let asks = format!("&max_subjects={max}");
            assert_eq!(scoped.compared(path, &asks)?, ALL, "{path}{asks}");
        }
    }

    // The reads compared are not of nothing: each scope has its own items.
    let given = scoped.get("scopes=decisions%2Foverlapping.md")?.body;
    let references = |scope: &str| {
        given
            .pointer(&format!("/{scope}/items"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("ref").cloned())
                    .collect::<Vec<_>>()
            })
            .with_context(|| format!("no items in {scope}: {given}"))
    };
    assert_eq!(references("tracked")?, ["ACME-1", "ACME-2"]);
    assert_eq!(references("raised")?, ["github:example-org/widgets#42"]);
    assert_eq!(
        references("record")?,
        [
            "ACME-1",
            "ACME-2",
            "github:example-org/widgets#42",
            "ACME-7"
        ]
    );

    let mut excluded = known();
    if let Some(items) = excluded.as_object_mut() {
        items.remove("ACME-7");
        items.remove("ACME-2");
    }
    scoped.answers(&excluded, &json!({}))?;
    scoped.every("two items are excluded", |path, _| match path {
        OVERLAPPING => &["record", "raised"],
        _ => &ALL,
    })
}

/// The one read is each scope's own read too when an item comes back malformed or too large. The
/// record read of [`OVERLAPPING`] then left an item out, so where it asks for later changes its
/// raised read asks for them too, and is not given.
#[test]
fn one_read_answers_dropped_items_as_each_read_does() -> Result<()> {
    let scoped = compared_records("context-one-read-spoiled")?;
    // An item with no status, and one too large even without its links.
    let mut malformed = item("ACME-1", "https://tracker.example/ACME-1");
    if let Some(fields) = malformed.as_object_mut() {
        fields.remove("status");
    }
    let mut large = item("ACME-2", "https://tracker.example/ACME-2");
    if let Some(fields) = large.as_object_mut() {
        for field in ["title", "status", "updated_at", "closed_at"] {
            fields.insert(field.to_owned(), json!("\u{1F600}".repeat(200)));
        }
    }
    let spoiled = with(
        with(
            with(known(), "ACME-1", malformed.clone()),
            "https://tracker.example/ACME-1#comment-2",
            malformed,
        ),
        "ACME-2",
        large,
    );
    scoped.answers(&spoiled, &json!({}))?;
    scoped.every("two items are dropped", |path, asks| match (path, asks) {
        (OVERLAPPING, "&later=true") => &["tracked", "record"],
        _ => &ALL,
    })?;
    let dropped = scoped.get("scopes=decisions%2Foverlapping.md")?.body;
    assert_eq!(
        dropped.pointer("/tracked/dropped"),
        Some(&json!(2)),
        "{dropped}"
    );
    assert_eq!(dropped.pointer("/raised/dropped"), None, "{dropped}");
    Ok(())
}

/// A run that fails, says it cannot answer, prints no answer or has no time says nothing of a
/// scope whose own read asks for less, so each scope is left to its own read. A record with no
/// subject needs no run.
#[test]
fn a_run_that_gives_no_context_leaves_each_scope_to_its_own_read() -> Result<()> {
    let scoped = compared_records("context-one-read-failed")?;
    for (what, script) in [
        ("it exits with a failure", "exit 3"),
        (
            "it says it cannot answer",
            r#"printf '%s' '{"unavailable": "the tracker is down"}'"#,
        ),
        ("it prints no answer", "printf 'no JSON'"),
    ] {
        scoped.program(script)?;
        scoped.every(what, |path, _| match path {
            SUBJECTLESS => &ALL,
            _ => &[],
        })?;
    }
    scoped.answers(&known(), &json!({}))?;
    assert_eq!(
        scoped.compared(OVERLAPPING, "&seconds=0")?,
        Vec::<&str>::new()
    );
    Ok(())
}

/// The pull request [`SOURCE`] is a message on, whose own address is its pull request form.
const PULL: &str = "https://github.com/example-org/widgets/pull/42";

/// [`known`] with [`ISSUE`] as a pull request, and with its item, or [`known`]'s for the key
/// `ACME-7`, as what the program answers `subject`.
fn known_by(subject: &str) -> Value {
    let pull = item("github:example-org/widgets#42", PULL);
    let known = with(known(), ISSUE, pull.clone());
    let named = if subject.starts_with("https://github.com/") {
        pull
    } else {
        item("ACME-7", "https://tracker.example/ACME-7")
    };
    with(known, subject, named)
}

/// A page of a GitHub item, with whatever follows its number, is the item's in both forms of its
/// address, so the run answers the scope that names it.
#[test]
fn a_page_of_a_github_item_is_the_items_in_either_form() -> Result<()> {
    let pages = [
        format!("{PULL}/"),
        format!("{ISSUE}/"),
        format!("{ISSUE}/comments/9"),
        format!("{PULL}/files?w=1#r2"),
    ];
    for (place, page) in pages.iter().enumerate() {
        let record = raised_on_the_issue(&format!("It tracks {page} today."));
        let scoped = Scoped::start(
            &format!("context-one-read-page-{place}"),
            &[("decisions/page.md", &record)],
        )?;
        scoped.answers(&known_by(page), &json!({}))?;
        assert_eq!(scoped.compared("decisions/page.md", "")?, ALL, "{page}");
        let given = scoped.get("scopes=decisions%2Fpage.md")?.body;
        assert_eq!(
            given.pointer("/tracked/subjects"),
            Some(&json!([page])),
            "{given}"
        );
        assert_eq!(
            given.pointer("/tracked/items/0/ref"),
            Some(&json!("github:example-org/widgets#42")),
            "{given}"
        );
    }
    Ok(())
}

/// The program may answer a subject with an item whose reference and address do not show it, as a
/// short link does, and that item may be another subject's too, so nothing in the answer tells of
/// it. A scope with a subject no item is known to answer is left to its own read, which gives the
/// item, or shows that there is none.
#[test]
fn a_scope_with_a_subject_of_no_known_item_is_left_to_its_own_read() -> Result<()> {
    let short = "https://tracker.example/i/4815";
    for (place, (subject, items)) in [
        (short, known_by(short)),
        ("ACME-404", known()),
        ("https://github.com/example-org/widgets", known()),
    ]
    .into_iter()
    .enumerate()
    {
        let record = raised_on_the_issue(&format!("It tracks {subject} today."));
        let scoped = Scoped::start(
            &format!("context-one-read-unknown-{place}"),
            &[("decisions/unknown.md", &record)],
        )?;
        scoped.answers(&items, &json!({}))?;
        assert_eq!(
            scoped.compared("decisions/unknown.md", "")?,
            ["record", "raised"],
            "{subject}"
        );
    }
    Ok(())
}

/// Two scopes at the program's own limit of subjects, whose union is past it: the record read's
/// subjects are the ones the program is asked, no scope loses a subject, and a scope the run did
/// not ask whole is not answered.
#[test]
fn a_union_past_the_programs_limit_leaves_a_scope_to_its_own_read() -> Result<()> {
    use std::fmt::Write as _;
    // The provenance names 28 keys the tracked read passes over, before the body's 6.
    let mut full = "---\ntype: decision\nstatus: decided\nquotes:\n".to_owned();
    for key in 100..128 {
        writeln!(
            full,
            "  - quote: \"ACME-{key} ships.\"\n    source: the planning call"
        )?;
    }
    full.push_str("---\nTracked by ACME-1, ACME-2, ACME-3, ACME-4, ACME-5 and ACME-6.\n");
    let scoped = Scoped::start("context-one-read-full", &[("decisions/full.md", &full)])?;
    scoped.answers(&known(), &json!({}))?;

    assert_eq!(
        scoped.compared("decisions/full.md", "")?,
        ["record", "raised"]
    );
    let (given, runs) = scoped.runs(|| scoped.get("scopes=decisions%2Ffull.md"))?;
    let asked = runs
        .first()
        .and_then(|run| run.get("subjects"))
        .and_then(Value::as_array)
        .context("the program was asked no subjects")?;
    assert_eq!(asked.len(), 30, "{runs:?}");
    assert_eq!(
        given.body.pointer("/record/subjects"),
        Some(&Value::Array(asked.clone()))
    );
    assert_eq!(
        given.body.pointer("/record/subjects_dropped"),
        Some(&json!(4))
    );
    Ok(())
}

/// Where the run does not show what a scope's own read would answer, that scope is not answered,
/// and the record read, whose request the run is, still is: a GitHub item that moved, which
/// comes back under another repository; and activity the program left out for want of room.
#[test]
fn a_scope_the_run_cannot_answer_alone_is_left_to_its_own_read() -> Result<()> {
    let record = raised_on_the_issue("Tracked by ACME-1.");
    let scoped = Scoped::start(
        "context-one-read-unsure",
        &[("decisions/unsure.md", &record)],
    )?;

    let moved = with(
        known(),
        ISSUE,
        item(
            "github:example-org/gadgets#9",
            "https://github.com/example-org/gadgets/issues/9",
        ),
    );
    scoped.answers(&moved, &json!({}))?;
    for asks in ["", SINCE] {
        assert_eq!(
            scoped.compared("decisions/unsure.md", asks)?,
            ["record"],
            "{asks:?}"
        );
    }

    let mut squeezed = item("ACME-1", "https://tracker.example/ACME-1");
    if let Some(fields) = squeezed.as_object_mut() {
        fields.insert("activity_omitted".to_owned(), json!(3));
    }
    scoped.answers(&with(known(), "ACME-1", squeezed), &json!({}))?;
    assert_eq!(
        scoped.compared("decisions/unsure.md", SINCE)?,
        ["record", "raised"]
    );
    // Without `since` no read asks for activity, so none is missing.
    assert_eq!(scoped.compared("decisions/unsure.md", "")?, ALL);

    scoped.answers(&known(), &json!({"activity_dropped": 1}))?;
    assert_eq!(scoped.compared("decisions/unsure.md", SINCE)?, ["record"]);
    Ok(())
}

/// `scopes` is one more scope of the route: it names a record that exists, comes with no other
/// scope, and answers only the callers the tree names. A tree with no context source answers
/// each read empty.
#[test]
fn the_one_read_is_refused_as_any_scoped_read_is() -> Result<()> {
    let scoped = Scoped::start("context-one-read-refused", &[])?;
    scoped.answers(&known(), &json!({}))?;
    for (query, status) in [
        ("scopes=decisions%2Fmissing.md", 404),
        ("scopes=", 400),
        ("scopes=decisions%2Fx.md&record=decisions%2Fx.md", 400),
        ("scopes=decisions%2Fx.md&since=yesterday", 400),
    ] {
        let (reply, runs) = scoped.runs(|| scoped.get(query))?;
        assert_eq!(reply.status, status, "{query}: {}", reply.body);
        assert_eq!(runs, Vec::<Value>::new(), "{query}");
    }
    let (reply, runs) = scoped.runs(|| {
        scoped.server.get(
            scoped.server.tailnet_address()?,
            "/v1/context?scopes=decisions%2Fx.md",
            &[("Tailscale-User-Login", "ada@example.com")],
        )
    })?;
    assert_eq!(reply.status, 403, "{}", reply.body);
    assert_eq!(runs, Vec::<Value>::new());

    let tree = support::fixture_clone("context-one-read-no-source")?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/a.md"), raised_on_the_issue("ACME-1"))?;
    git(&tree, &["add", "."])?;
    commit(&tree, "a record of a tree with no context source")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = Server::start(&tree, &[])?;
    let empty = server.get(
        server.tailnet_address()?,
        "/v1/context?scopes=decisions%2Fa.md",
        &[("Tailscale-User-Login", CYCLE)],
    )?;
    let one = json!({"window": "record:decisions/a.md", "subjects": [], "items": []});
    assert_eq!(
        empty.body,
        json!({"tracked": one, "record": one, "raised": one})
    );
    Ok(())
}
