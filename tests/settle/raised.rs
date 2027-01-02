//! A record that names no item is read against the pull requests and issues it was raised on: the
//! GitHub items its provenance cites.

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use super::{fixture, ran, stored_at, today, Extras, Model, ALL, SETTLE};

const PATH: &str = "questions/raised.md";

/// An open question that Ada's message `pointer` asks, whose body says `body`.
fn raised_on(pointer: &str, body: &str) -> String {
    format!(
        "---\ntype: question\nstatus: open\nowner: Grace Hopper\n\
         question: Does the widget build at its head?\nsource: {pointer}\nquotes:\n  \
         - quote: \"Please build the widget.\"\n    source: {pointer}\n    tier: 3\n---\n{body}\n"
    )
}

/// The store's copy of the message `pointer` that asks, written at `ts`.
fn asking(pointer: &str, ts: &str) -> Value {
    stored_at(
        pointer,
        "github:acme/widgets",
        "Widget",
        "Please build the widget.",
        ts,
    )
}

/// A question that names no item closes once the pull request it was raised on is merged and the
/// model reads that this settles it. The model is told how to read such a record. Control: a
/// question raised on the same pull request that tracks an open item stays open and unasked, so
/// the source is read only when there is nothing else.
#[test]
fn a_record_that_names_no_item_is_read_against_its_pull_request() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let fixture = fixture(
        "settle-raised",
        Some(SETTLE),
        &[
            (PATH, raised_on(pointer, "Ada asks for a build.")),
            (
                "questions/tracks.md",
                raised_on(pointer, "Ada asks for a build. ACME-1 tracks it."),
            ),
        ],
        &[("acme/widgets#12", "merged"), ("ACME-1", "open")],
        &Extras {
            stored: vec![asking(pointer, "2026-11-18T18:30:00Z")],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(PATH)?, "answered", "{}", ran(&run));
    assert_eq!(fixture.status("questions/tracks.md")?, "open");
    let text = fixture.text(PATH)?;
    assert!(
        text.contains(&format!(
            "Closed by state: acme/widgets#12 is merged (read {})",
            today()
        )) && text.contains("https://github.com/acme/widgets/pull/12"),
        "{text}"
    );
    let requests = fixture.model.requests()?;
    ensure!(requests.len() == 1, "{} calls", requests.len());
    let told = requests
        .first()
        .and_then(|request| request.pointer("/system/1/text"))
        .and_then(Value::as_str)
        .context("the call has no second instruction")?;
    assert!(told.starts_with("The record names no work item."), "{told}");
    Ok(())
}

/// When the model reads that its pull request does not settle it, the record stays open with that
/// as its line, and the next pass asks nothing while the pull request keeps its state. The store
/// holds no message `github:acme/widgets#12`, as it holds none for most pull requests, so the line
/// and the model's words in it name the pull request with no scheme: the server refuses the
/// citation.
#[test]
fn a_record_its_pull_request_does_not_settle_is_asked_about_once() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let fixture = fixture(
        "settle-raised-open",
        Some(SETTLE),
        &[(PATH, raised_on(pointer, "Ada also owes the gadget."))],
        &[("acme/widgets#12", "closed")],
        &Extras {
            stored: vec![asking(pointer, "2026-11-18T18:30:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.model.answer(
        200,
        Model::says(false, "github:acme/widgets#12 left the gadget owed."),
    )?;
    let first = fixture.settle(&ALL)?;
    let after = fixture.text(PATH)?;
    assert!(
        after.trim_end().ends_with(&format!(
            "Still open: acme/widgets#12 is closed (read {}): acme/widgets#12 left the gadget owed.",
            today()
        )),
        "{}",
        ran(&first)
    );
    fixture
        .model
        .answer(200, Model::says(true, "It shipped."))?;
    let second = fixture.settle(&ALL)?;
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&second));
    assert_eq!(fixture.text(PATH)?, after);
    Ok(())
}

/// A record keeps the lines that earlier versions wrote with the item's pointer in them, each a
/// citation the store then resolved: one an earlier pass read stays unasked, and one a pass closed
/// and someone reopened stays open.
#[test]
fn a_line_that_names_the_pull_request_by_its_pointer_still_counts() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let raised_with = |line: &str| raised_on(pointer, &format!("Ada asks for a build.\n\n{line}"));
    let fixture = fixture(
        "settle-raised-pointer",
        Some(SETTLE),
        &[
            (
                PATH,
                raised_with(
                    "Still open: github:acme/widgets#12 is merged (read 2026-12-01): No build ran.",
                ),
            ),
            (
                "questions/reopened.md",
                raised_with(
                    "Closed by state: github:acme/widgets#12 is merged (read 2026-12-01)\n\n\
                     Reopened: no build ran.",
                ),
            ),
        ],
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![
                asking(pointer, "2026-11-18T18:30:00Z"),
                asking("github:acme/widgets#12", "2026-11-18T18:00:00Z"),
            ],
            ..Extras::default()
        },
    )?;
    let before = fixture.main()?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("questions/raised.md: it already holds a `Still open:` line")
            && run
                .stdout
                .contains("questions/reopened.md: it already holds a `Closed by state:` line"),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.model.requests()?.len(), 0);
    assert_eq!(fixture.main()?, before);
    Ok(())
}

/// A record raised on an issue is read against what was written there as it was closed: the
/// model gets those words, and is told that only they settle it. Controls: a record raised on an
/// issue closed with no word is left unasked, and so is one with both issues behind it. A record
/// that tracks the first issue is asked about it with those words too, but not told that only they
/// settle it.
#[test]
fn an_issue_settles_a_record_by_what_was_written_as_it_closed() -> Result<()> {
    let (said, silent) = ("github:acme/plans#3/comment/5", "github:acme/plans#4");
    let both = raised_on(said, "Ada asks for the plan.").replace(
        "quotes:\n",
        &format!("quotes:\n  - quote: \"Also this.\"\n    source: {silent}\n    tier: 3\n"),
    );
    let fixture = fixture(
        "settle-raised-issue",
        Some(SETTLE),
        &[
            (PATH, raised_on(said, "Ada asks for the plan.")),
            ("questions/both.md", both),
            ("questions/silent.md", raised_on(silent, "Ada asks.")),
            (
                "questions/tracks.md",
                raised_on(
                    "echo:CHAT/1",
                    "https://github.com/acme/plans/issues/3 tracks it.",
                ),
            ),
        ],
        &[("acme/plans#3", "closed"), ("acme/plans#4", "closed")],
        &Extras {
            stored: vec![asking(said, "2026-11-18T18:30:00Z")],
            closing: &[(
                "acme/plans#3",
                "2026-11-18T19:00:00Z",
                "The plan is posted.\nClosing this.",
            )],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(PATH)?, "closed", "{}", ran(&run));
    let text = fixture.text(PATH)?;
    assert!(
        text.contains("https://github.com/acme/plans/issues/3"),
        "{text}"
    );
    for left in ["questions/both.md", "questions/silent.md"] {
        assert_eq!(fixture.status(left)?, "open", "{left}");
        assert!(!fixture.text(left)?.contains("Still open:"), "{left}");
    }
    let words = "Written as it was closed: The plan is posted. Closing this.";
    let mut told = Vec::new();
    for (request, asked) in fixture.model.requests()?.iter().zip(fixture.model.asked()?) {
        let how = request.pointer("/system/1/text").and_then(Value::as_str);
        told.push((
            how.is_some_and(|how| how.contains("those closing words state outright")),
            asked.contains(words),
        ));
    }
    told.sort_unstable();
    assert_eq!(told, [(false, true), (true, true)], "{}", ran(&run));
    Ok(())
}

/// A request written after the words an issue was closed with, though before the close itself, is
/// not answered by them: the record stays open with no call. Control: a request written before
/// those words closes.
#[test]
fn a_message_written_after_the_closing_words_keeps_the_record_open() -> Result<()> {
    let (before, between) = (
        "github:acme/plans#3/comment/5",
        "github:acme/plans#3/comment/7",
    );
    let fixture = fixture(
        "settle-raised-between",
        Some(SETTLE),
        &[
            ("questions/before.md", raised_on(before, "Ada asks.")),
            ("questions/between.md", raised_on(between, "Ada asks.")),
        ],
        &[("acme/plans#3", "closed")],
        &Extras {
            stored: vec![
                asking(before, "2026-11-18T18:30:00Z"),
                asking(between, "2026-11-18T19:04:00Z"),
            ],
            closed: &[("acme/plans#3", "2026-11-18T19:06:00Z")],
            closing: &[(
                "acme/plans#3",
                "2026-11-18T19:00:00Z",
                "It is deployed everywhere.",
            )],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(fixture.status("questions/between.md")?, "open");
    assert!(
        run.stdout.contains(&format!("it cites {between}, written")),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.status("questions/before.md")?, "closed");
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&run));
    Ok(())
}

/// A record is left as it is, with no call and no line, unless it rests on settled pull requests,
/// or on closed issues with their closing words, alone. Each of these records has something else beside, or in place of, the merged #12 that
/// [`a_record_that_names_no_item_is_read_against_its_pull_request`] closes its record on.
#[test]
fn a_record_that_rests_on_anything_else_is_left() -> Result<()> {
    let merged = "github:acme/widgets#12/comment/5";
    let also = |source: &str| {
        raised_on(merged, "Ada asks for a build.").replace(
            "quotes:\n",
            &format!("quotes:\n  - quote: \"Build it.\"\n    source: {source}\n    tier: 3\n"),
        )
    };
    let records = [
        // An issue closed with no word, which does not say what was decided there.
        (
            "questions/issue.md",
            raised_on("github:acme/plans#3/comment/5", "Ada asks."),
        ),
        ("questions/and-issue.md", also("github:acme/plans#3")),
        // A pull request that is still open, and one the context source does not know.
        (
            "questions/open.md",
            raised_on("github:acme/widgets#13/comment/5", "Ada asks."),
        ),
        ("questions/and-open.md", also("github:acme/widgets#13")),
        ("questions/and-unknown.md", also("github:acme/widgets#99")),
        // A source that is no message on a GitHub item.
        ("questions/and-chat.md", also("echo:CHAT/1")),
        (
            "questions/and-commit.md",
            also("github:acme/widgets@0123456789abcdef0123456789abcdef01234567"),
        ),
        ("questions/and-call.md", also("the planning call")),
        // Its own text names another item.
        (
            "questions/and-names.md",
            raised_on(merged, "Then github:acme/widgets#14 needs it too."),
        ),
    ];
    let fixture = fixture(
        "settle-raised-left",
        Some(SETTLE),
        &records,
        &[
            ("acme/plans#3", "closed"),
            ("acme/widgets#13", "open"),
            ("acme/widgets#12", "merged"),
            ("acme/widgets#14", "merged"),
        ],
        &Extras::default(),
    )?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 9 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert!(fixture.model.requests()?.is_empty(), "{}", ran(&run));
    for (path, text) in &records {
        assert_eq!(&fixture.text(path)?, text, "{path}");
    }
    Ok(())
}

/// A request written on a pull request after it closed is not over because it closed: the record
/// stays open with no call, though that comment moved the pull request's `updated_at` past it.
/// Control: a request written before the close, on the same pull request, closes.
#[test]
fn a_message_written_after_the_pull_request_closed_keeps_the_record_open() -> Result<()> {
    let (before, after) = (
        "github:acme/widgets#12/comment/5",
        "github:acme/widgets#12/comment/6",
    );
    let fixture = fixture(
        "settle-raised-after",
        Some(SETTLE),
        &[
            ("questions/before.md", raised_on(before, "Ada asks.")),
            ("questions/after.md", raised_on(after, "Ada asks.")),
        ],
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![
                asking(before, "2026-11-18T18:30:00Z"),
                asking(after, "2026-11-19T18:30:00Z"),
            ],
            updated: &[("acme/widgets#12", "2026-11-19T18:30:00Z")],
            closed: &[("acme/widgets#12", "2026-11-19T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(fixture.status("questions/after.md")?, "open");
    assert!(
        run.stdout.contains(&format!("it cites {after}, written")),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.status("questions/before.md")?, "answered");
    assert_eq!(fixture.model.requests()?.len(), 1, "{}", ran(&run));
    Ok(())
}

/// A pull request that comes back with no closing time leaves the record unreadable: nothing says
/// whether the message it cites was written before the close or after it.
#[test]
fn a_pull_request_with_no_closing_time_is_not_judged() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let fixture = fixture(
        "settle-raised-no-time",
        Some(SETTLE),
        &[(PATH, raised_on(pointer, "Ada asks for a build."))],
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![asking(pointer, "2026-11-18T18:30:00Z")],
            closed: &[("acme/widgets#12", "")],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;
    assert_eq!(fixture.status(PATH)?, "open", "{}", ran(&run));
    assert!(
        run.stdout.contains(&format!(
            "settle: unreadable {PATH}: github:acme/widgets#12 gives no time of its last change"
        )),
        "{}",
        ran(&run)
    );
    assert!(fixture.model.requests()?.is_empty(), "{}", ran(&run));
    Ok(())
}

/// A record whose only names are of the forms the table's `not_items` lists tracks nothing, so it
/// is read against its pull request. `ctx context` answers each read apart: `--tracked` with that
/// name alone, and `--raised` with the pull request alone.
#[test]
fn a_name_that_is_no_item_does_not_hide_the_pull_request() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let fixture = fixture(
        "settle-raised-not-items",
        Some(&format!("{SETTLE}not_items = ['^ACME-256$']\n")),
        &[(PATH, raised_on(pointer, "Its digest is ACME-256."))],
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![asking(pointer, "2026-11-18T18:30:00Z")],
            ..Extras::default()
        },
    )?;
    for (scope, subjects) in [
        ("--tracked", json!(["ACME-256"])),
        (
            "--raised",
            json!(["https://github.com/acme/widgets/issues/12"]),
        ),
    ] {
        let asked = fixture.client(&fixture.origin, &["--json", "context", scope, PATH])?;
        let answer: Value = serde_json::from_str(&asked.stdout)?;
        assert_eq!(
            answer.pointer("/data/subjects"),
            Some(&subjects),
            "{scope}: {}",
            ran(&asked)
        );
    }
    let run = fixture.settle(&ALL)?;
    assert_eq!(fixture.status(PATH)?, "answered", "{}", ran(&run));
    Ok(())
}

/// A record that names no item is read twice, and the first read, of what it tracks, asks the
/// context source nothing. So when the source gives no answer, three such records in a row end the
/// pass all the same.
#[test]
fn a_pass_stops_when_the_source_answers_for_no_pull_request() -> Result<()> {
    let pointer = "github:acme/widgets#12/comment/5";
    let paths = [1, 2, 3, 4, 5].map(|n| format!("questions/raised-{n}.md"));
    let fixture = fixture(
        "settle-raised-source-down",
        Some(SETTLE),
        &paths
            .each_ref()
            .map(|path| (path.as_str(), raised_on(pointer, "Ada asks for a build."))),
        &[("acme/widgets#12", "merged")],
        &Extras {
            stored: vec![asking(pointer, "2026-11-18T18:30:00Z")],
            fails_when: Some("true"),
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 1, "{}", ran(&run));
    assert_eq!(
        run.stdout
            .matches(": the context source was unavailable for the last 3 records, so this one was not read\n")
            .count(),
        2,
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.program_runs()?.len(), 3, "{}", ran(&run));
    Ok(())
}
