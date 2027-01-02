//! The renderer: code writes every byte of a record, from the verdict, the status table and the
//! record's own text, so the same verdict gives the same bytes.

use anyhow::{anyhow, Context as _, Result};
use chrono::NaiveDate;
use serde_json::{json, Value};

use ctx_memory::extract::{inventory, render, verdict};
use ctx_memory::extract_toml::Config;
use ctx_memory::records_schema::{SchemaFile, Validators};
use ctx_memory::tree::parse_yaml;
use ctx_memory::unit::{joins::Matched, Unit};

use super::{answered, fixture_schemas, message, question_unit, record, unit, ANSWER, REPLY, ROOT};

/// What the fixture tree's schema for its type finds wrong with the record `content`.
fn findings(content: &str) -> Result<Vec<String>> {
    let files: Vec<SchemaFile> = fixture_schemas()?
        .into_iter()
        .map(|(kind, text)| SchemaFile {
            path: format!("schemas/{kind}.yaml"),
            kind,
            text,
        })
        .collect();
    Validators::build(&files)?.findings(content)
}

const TODAY: &str = "2026-12-19";
const QUESTION_RAW: &str = "---\ntype: question\nstatus: open\ntitle: 'When does the widget release launch?'\nquestion: >-\n  When does the widget\n  release launch?\nrevisit_by: 2026-11-13\nowner: Kim Lee\nquotes:\n  - quote: \"Could someone confirm the launch date for the widget release?\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 1\n---\nAsked in the release channel.\n";

fn today() -> Result<NaiveDate> {
    Ok(TODAY.parse()?)
}

fn parsed(answer: &Value) -> Result<verdict::Verdict> {
    verdict::parse(answer).map_err(|reasons| anyhow!("{reasons:?}"))
}

/// The one record `answer` edits on `unit`, applied to `raw`.
fn edited(unit: &Unit, answer: &Value, raw: &str) -> Result<String> {
    let plan = render::plan(unit, &parsed(answer)?, &Config::default(), today()?)?;
    let [edit] = plan.edits.as_slice() else {
        anyhow::bail!("one edit, not {}", plan.edits.len());
    };
    render::apply(raw, edit)
}

/// A settled question gets its status, the quote it lacks and one `## Changes` line; its title
/// and question, however they are written, keep their bytes; and the same verdict applied to
/// the result changes nothing.
#[test]
fn applying_a_verdict_twice_edits_nothing_the_second_time() -> Result<()> {
    let question = question_unit()?;
    let once = edited(&question, &answered(), QUESTION_RAW)?;
    assert!(once.contains("\nstatus: answered\n"), "{once}");
    assert!(
        once.contains("\ntitle: 'When does the widget release launch?'\nquestion: >-\n  When does the widget\n  release launch?\n"),
        "{once}"
    );
    // With no `[tiers]`, the colleague is a counterparty: tier 1.
    assert!(
        once.contains(&format!(
            "  - quote: \"{ANSWER}\"\n    source: \"{REPLY}\"\n    tier: 1\n---\n"
        )),
        "{once}"
    );
    assert!(
        once.ends_with(&format!(
            "Asked in the release channel.\n\n## Changes\n\n- 2026-10-30 answered: \"{ANSWER}\" ({REPLY})\n"
        )),
        "{once}"
    );
    assert_eq!(edited(&question, &answered(), &once)?, once);
    Ok(())
}

/// Rows are written from the bottom up, so the line a numbered row's outcome inserts moves no
/// row the same edit writes later: with a decision listed before an action, each outcome still
/// lands in its own row. A build that writes in the edit's order puts the action's outcome on
/// the table's separator row.
#[test]
fn row_outcomes_listed_top_first_each_land_in_their_own_row() -> Result<()> {
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\nstatus: held\n---\n# Weekly sync\n\n## Decisions\n\n1. Ship the beta on Monday\n2. Keep the old API\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Kim | Draft the plan |\n";
    let write = |id: &str, text: &str| render::RowWrite {
        id: id.to_owned(),
        pointer: "drive:1notes000000000000000000000".to_owned(),
        text: text.to_owned(),
    };
    let edit = render::Edit {
        rows: vec![
            write(
                "d1",
                "2026-10-30: shipped (drive:1notes000000000000000000000)",
            ),
            write(
                "a1",
                "2026-10-30: drafted (drive:1notes000000000000000000000)",
            ),
        ],
        ..render::Edit::default()
    };
    let written = render::apply(raw, &edit)?;
    assert!(
        written.contains("\n1. Ship the beta on Monday\n   Outcome 2026-10-30: shipped (drive:1notes000000000000000000000)\n2. Keep the old API\n"),
        "{written}"
    );
    assert!(
        written.contains("\n| --- | --- |\n| Kim | Draft the plan; outcome 2026-10-30: drafted (drive:1notes000000000000000000000) |\n"),
        "{written}"
    );
    Ok(())
}

/// A meeting row's outcome lands at the end of a table row's last cell, so the table keeps one
/// row a line, and as one indented line under a numbered row.
#[test]
fn a_row_outcome_lands_in_its_row_and_the_table_keeps_one_row_a_line() -> Result<()> {
    let notes = "drive:1notes000000000000000000000";
    let notes_text = "Kim drafted the plan and shared it with the team.\nThe beta ships on Monday.";
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: held\nquote: Weekly sync\nsource: gcal:primary/weeklysync0000_20261030T173000Z\ntier: 3\n---\n# Weekly sync\n\n## Decisions\n\n1. Ship the beta on Monday\n2. Keep the old API\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Kim | Draft the plan |\n| Bo | Book the room |\n";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "held",
        (notes, "The beta ships on Monday."),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "rows".to_owned(),
            json!([
                {"id": "d1", "text": "Ship the beta on Monday", "open": true},
                {"id": "d2", "text": "Keep the old API", "open": true},
                {"id": "a1", "text": "Kim | Draft the plan", "open": true},
                {"id": "a2", "text": "Bo | Book the room", "open": true}
            ]),
        );
    }
    let meeting = unit(&json!({
        "thread_key": notes,
        "messages": [{
            "pointer": notes, "window": super::W1, "ts": "2026-10-30T18:40:00Z",
            "stream": "drive", "kind": "drive", "author": "Kim Lee", "author_kind": "person",
            "title": "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
            "text": notes_text, "new": true, "cited": false
        }],
        "records": [view]
    }))?;
    let answer = json!({
        "records": [{
            "id": "r1", "evidence": [],
            "rows": [
                {"row": "a1", "outcome": "Plan drafted | shared\nwith the team", "pointer": notes, "quote": "Kim drafted the plan and shared it with the team."},
                {"row": "d1", "outcome": "The beta ships on Monday", "pointer": notes, "quote": "The beta ships on Monday."}
            ]
        }],
        "new_records": [],
        "dispositions": []
    });
    let written = edited(&meeting, &answer, raw)?;
    assert!(
        written.contains(&format!(
            "\n| Kim | Draft the plan; outcome 2026-10-30: Plan drafted / shared with the team ({notes}) |\n| Bo | Book the room |\n"
        )),
        "{written}"
    );
    assert!(
        written.contains(&format!(
            "\n1. Ship the beta on Monday\n   Outcome 2026-10-30: The beta ships on Monday ({notes})\n2. Keep the old API\n"
        )),
        "{written}"
    );
    let table: Vec<&str> = written
        .lines()
        .skip_while(|line| !line.starts_with("## Actions"))
        .filter(|line| line.starts_with('|'))
        .collect();
    assert_eq!(table.len(), 4, "{written}");
    assert!(
        table
            .iter()
            .all(|line| line.ends_with('|') && line.matches('|').count() == 3),
        "{table:?}"
    );
    assert_eq!(edited(&meeting, &answer, &written)?, written);
    Ok(())
}

/// A meeting's action row links the commitment it mints, at the end of the row's last cell,
/// once; the minted commitment is a new record of its own.
#[test]
fn a_meeting_action_row_links_the_commitment_it_mints() -> Result<()> {
    let notes = "drive:1notes000000000000000000000";
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: held\nquote: Weekly sync\nsource: gcal:primary/weeklysync0000_20261030T173000Z\ntier: 3\n---\n# Weekly sync\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Kim | Draft the plan |\n| Bo | Book the room |\n";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "held",
        (notes, "Bo books the room for Friday."),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "rows".to_owned(),
            json!([
                {"id": "a1", "text": "Kim | Draft the plan", "open": true},
                {"id": "a2", "text": "Bo | Book the room", "open": true}
            ]),
        );
    }
    let meeting = unit(&json!({
        "thread_key": notes,
        "messages": [{
            "pointer": notes, "window": super::W1, "ts": "2026-10-30T18:40:00Z",
            "stream": "drive", "kind": "drive", "author": "Kim Lee", "author_kind": "person",
            "title": "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
            "text": "Bo books the room for Friday.", "new": true, "cited": false
        }],
        "records": [view]
    }))?;
    let answer = json!({
        "records": [{"id": "r1", "evidence": []}],
        "new_records": [{
            "key": "book-the-room", "type": "commitment", "title": "Bo books the room",
            "item": "Book the room for Friday.", "owner": "Bo Berg", "owner_note": null,
            "date": null, "waiting_on": [], "state": "open",
            "quotes": [{"pointer": notes, "quote": "Bo books the room for Friday."}],
            "from_row": {"id": "r1", "row": "a2"}
        }],
        "dispositions": []
    });
    let plan = render::plan(&meeting, &parsed(&answer)?, &Config::default(), today()?)?;
    assert!(plan
        .new
        .iter()
        .any(|file| file.path == "commitments/book-the-room.md"));
    let [edit] = plan.edits.as_slice() else {
        anyhow::bail!("one edit, not {}", plan.edits.len());
    };
    let written = render::apply(raw, edit)?;
    assert!(
        written.contains(
            "\n| Kim | Draft the plan |\n| Bo | Book the room [[commitments/book-the-room]] |\n"
        ),
        "{written}"
    );
    assert_eq!(render::apply(&written, edit)?, written);
    Ok(())
}

/// The record rules have the model name nobody as `unassigned` with a note that says why: a new
/// record keeps that note, which its schema requires, and gets the default without one. Control:
/// a named owner is written with no note.
#[test]
fn a_new_record_nobody_owns_keeps_the_note_that_says_why() -> Result<()> {
    let question = question_unit()?;
    let why = "Asked to the channel; nobody is named to answer";
    for (owner, note, expected) in [
        ("unassigned", why, Some(why)),
        ("Unassigned", why, Some(why)),
        ("", why, Some(why)),
        ("unassigned", "", Some(render::NO_OWNER)),
        ("Kim Lee", why, None),
    ] {
        let answer = json!({
            "records": [{"id": "r1", "evidence": []}],
            "new_records": [{
                "key": "launch-question", "type": "question", "title": "The launch question",
                "item": "When does the widget release launch?", "owner": owner,
                "owner_note": note, "state": "open",
                "quotes": [{"pointer": REPLY, "quote": ANSWER}]
            }],
            "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
        });
        let plan = render::plan(&question, &parsed(&answer)?, &Config::default(), today()?)?;
        let [file] = plan.new.as_slice() else {
            anyhow::bail!("one new record, not {}", plan.new.len());
        };
        let fields = match expected {
            Some(note) => format!("\nowner: unassigned\nowner_note: \"{note}\"\n"),
            None => format!("\nowner: \"{owner}\"\nquotes:"),
        };
        assert!(file.content.contains(&fields), "{}", file.content);
        let findings = findings(&file.content)?;
        assert_eq!(findings, Vec::<String>::new(), "{}", file.content);
    }
    Ok(())
}

/// A message that hands an item to nobody leaves it `unassigned` with a note that quotes it, and
/// one that names an owner takes the note out, so no record says nobody owns what somebody does.
/// Both pass the schema.
#[test]
fn an_owner_change_writes_the_note_or_takes_it_out() -> Result<()> {
    let question = question_unit()?;
    let to = |owner: &str| {
        json!({
            "records": [{"id": "r1", "evidence": [], "changes": [
                {"field": "owner", "value": owner, "pointer": REPLY, "quote": ANSWER}
            ]}],
            "new_records": [],
            "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
        })
    };
    let note = format!("\nowner_note: \"No owner since 2026-10-30: {ANSWER}\"\n");
    let left = edited(&question, &to("unassigned"), QUESTION_RAW)?;
    assert!(left.contains("\nowner: unassigned\n"), "{left}");
    assert!(left.contains(&note), "{left}");
    assert_eq!(findings(&left)?, Vec::<String>::new(), "{left}");
    let taken = edited(&question, &to("Ana Ortiz"), &left)?;
    assert!(taken.contains("\nowner: \"Ana Ortiz\"\n"), "{taken}");
    assert!(!taken.contains("owner_note"), "{taken}");
    assert_eq!(findings(&taken)?, Vec::<String>::new(), "{taken}");
    Ok(())
}

/// A list a message empties is written as an empty list, which its type's schema accepts, and not as
/// a name with nothing after it, which YAML reads as null; names a later message gives take its
/// place.
#[test]
fn an_emptied_list_is_written_as_an_empty_list() -> Result<()> {
    let question = question_unit()?;
    let to = |names: &Value| {
        json!({
            "records": [{"id": "r1", "evidence": [], "changes": [
                {"field": "waiting_on", "value": names, "pointer": REPLY, "quote": ANSWER}
            ]}],
            "new_records": [],
            "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
        })
    };
    let named = "\nwaiting_on:\n  - \"Kim Lee\"\n  - \"Bo Chen\"\n";
    let both = json!(["Kim Lee", "Bo Chen"]);
    let waiting = edited(&question, &to(&both), QUESTION_RAW)?;
    assert!(waiting.contains(named), "{waiting}");
    let emptied = edited(&question, &to(&json!([])), &waiting)?;
    assert!(emptied.contains("\nwaiting_on: []\n"), "{emptied}");
    assert_eq!(findings(&emptied)?, Vec::<String>::new(), "{emptied}");
    let again = edited(&question, &to(&both), &emptied)?;
    assert!(again.contains(named), "{again}");
    assert_eq!(findings(&again)?, Vec::<String>::new(), "{again}");
    Ok(())
}

/// A new record of each mintable type, with no date and no owner where its type has them,
/// renders the review date 14 days after its source message and `owner: unassigned` with its
/// note, and passes its type's schema. Control: the commitment without `due` fails its schema.
#[test]
fn a_new_record_of_each_mintable_type_renders_its_review_date_and_passes_its_schema() -> Result<()>
{
    let event = "gcal:primary/launchreview00_20261030T173000Z";
    let mut question = question_unit()?;
    question.events.insert(
        REPLY.to_owned(),
        Matched {
            event: event.to_owned(),
            start: "2026-10-30T17:30:00Z".parse()?,
        },
    );
    let quote = json!([{"pointer": REPLY, "quote": ANSWER}]);
    let minted = |kind: &str, key: &str| {
        json!({
            "key": key, "type": kind, "title": format!("The launch {kind}"),
            "item": "The widget release launches on November 12.", "owner": null,
            "owner_note": null, "date": null, "waiting_on": [], "state": "open", "quotes": quote
        })
    };
    let mut meeting = minted("meeting", "launch-review");
    let mut metric = minted("metric", "launch-count");
    if let (Some(meeting), Some(metric)) = (meeting.as_object_mut(), metric.as_object_mut()) {
        meeting.insert("state".to_owned(), json!("scheduled"));
        meeting.insert("attendees".to_owned(), json!(["kim@example.com"]));
        meeting.insert("event".to_owned(), json!(REPLY));
        metric.insert("state".to_owned(), json!("current"));
        metric.insert("name".to_owned(), json!("launches"));
        metric.insert("value".to_owned(), json!(1));
        metric.insert("unit".to_owned(), json!("launch"));
        metric.insert("as_of".to_owned(), json!("2026-10-30"));
    }
    let answer = json!({
        "records": [{"id": "r1", "evidence": []}],
        "new_records": [
            minted("question", "launch-question"),
            minted("commitment", "launch-commitment"),
            minted("decision", "launch-decision"),
            meeting,
            metric
        ],
        "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
    });
    let plan = render::plan(&question, &parsed(&answer)?, &Config::default(), today()?)?;
    let file = |path: &str| -> Result<String> {
        plan.new
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.content.clone())
            .with_context(|| format!("no new {path}"))
    };
    for (path, field) in [
        ("questions/launch-question.md", "revisit_by"),
        ("commitments/launch-commitment.md", "due"),
        ("decisions/launch-decision.md", "revisit_by"),
    ] {
        let content = file(path)?;
        assert!(
            content.contains(&format!("\n{field}: 2026-11-13\n")),
            "{content}"
        );
        assert!(content.contains("\nowner: unassigned\n"), "{content}");
        assert!(
            content.contains("\nowner_note: \"No source names a person who must act\"\n"),
            "{content}"
        );
        assert!(
            content.contains("\nNo date stated; review by 2026-11-13\n"),
            "{content}"
        );
        assert_eq!(findings(&content)?, Vec::<String>::new(), "{content}");
    }
    for path in ["meetings/launch-review.md", "metrics/launch-count.md"] {
        let content = file(path)?;
        assert_eq!(findings(&content)?, Vec::<String>::new(), "{content}");
    }
    let meeting = file("meetings/launch-review.md")?;
    for field in [
        "\nseries: \"launchreview00\"\n",
        "\nattendees:\n  - \"kim@example.com\"\n",
        "\nevent: \"gcal:primary/launchreview00_20261030T173000Z\"\n",
    ] {
        assert!(meeting.contains(field), "{meeting}");
    }
    // A new meeting with no date takes its source message's day, never the 14-day review date.
    assert!(meeting.contains("\ndate: 2026-10-30\n"), "{meeting}");
    assert!(!meeting.contains("2026-11-13"), "{meeting}");
    let commitment = file("commitments/launch-commitment.md")?;
    let without_due = commitment
        .lines()
        .filter(|line| !line.starts_with("due:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_ne!(findings(&without_due)?, Vec::<String>::new());
    Ok(())
}

/// A new meeting has the event its answer names it by: the pointer of the notes it is of stands for the
/// event ctx matched them to. A quote of the notes says nothing, since notes speak of other meetings
/// too, on the same day or a later one. Controls: a title, an event the unit does not hold, a stated
/// day that is not the event's, and an event two new meetings name each give none.
#[test]
fn a_new_meeting_has_the_event_its_answer_names_it_by() -> Result<()> {
    const EVENT: &str = "gcal:primary/weeklysync0000_20261030T173000Z";
    const OTHER: &str = "gcal:primary/designreview00_20261030T200000Z";
    let mut event = message(
        OTHER,
        "2026-10-30T20:00:00Z",
        "Kim Lee",
        "U0KIM",
        "When: 20:00",
    );
    if let Some(event) = event.as_object_mut() {
        event.insert("kind".to_owned(), json!("calendar"));
    }
    let thread = unit(&json!({
        "messages": [
            message(REPLY, "2026-10-30T18:05:00Z", "Kim Lee", "U0KIM", ANSWER),
            event
        ],
        "events": {REPLY: {"event": EVENT, "start": "2026-10-30T17:30:00Z"}}
    }))?;
    let sync = Some("2026-10-30");
    for (case, meetings, expected) in [
        ("the notes' own", vec![(REPLY, sync)], vec![Some(EVENT)]),
        ("no day stated", vec![(REPLY, None)], vec![Some(EVENT)]),
        (
            "the day before",
            vec![(REPLY, Some("2026-10-29"))],
            vec![Some(EVENT)],
        ),
        (
            "an event of the unit",
            vec![(OTHER, sync)],
            vec![Some(OTHER)],
        ),
        (
            "spoken of",
            vec![(REPLY, sync), ("", sync)],
            vec![Some(EVENT), None],
        ),
        ("another day", vec![(REPLY, Some("2026-11-06"))], vec![None]),
        ("a title", vec![("Weekly sync", sync)], vec![None]),
        ("an event not held", vec![(EVENT, sync)], vec![None]),
        (
            "two name it",
            vec![(REPLY, sync), (REPLY, sync)],
            vec![None, None],
        ),
    ] {
        let minted: Vec<Value> = meetings
            .iter()
            .enumerate()
            .map(|(number, (event, date))| {
                json!({
                    "key": format!("meeting-{number}"), "type": "meeting", "title": "A meeting",
                    "item": "A meeting.", "state": "held", "date": date, "event": event,
                    "attendees": ["Kim Lee"], "quotes": [{"pointer": REPLY, "quote": ANSWER}]
                })
            })
            .collect();
        let answer = json!({"records": [], "new_records": minted,
            "dispositions": [{"pointer": OTHER, "reason": "nothing-new"}]});
        let plan = render::plan(&thread, &parsed(&answer)?, &Config::default(), today()?)?;
        let written: Vec<Option<&str>> = plan
            .new
            .iter()
            .map(|file| {
                file.content
                    .lines()
                    .find_map(|line| line.strip_prefix("event: "))
                    .map(|event| event.trim_matches('"'))
            })
            .collect();
        assert_eq!(written, expected, "{case}");
    }
    Ok(())
}

/// A new current metric supersedes every older current value of its own series name, with
/// `superseded_by` and no text, and leaves another series alone.
#[test]
fn a_current_metric_supersedes_only_older_values_of_its_name() -> Result<()> {
    let spend = "slack:C0EXAMPLE06/1794600000.000100";
    let spend_text = "Daily spend: 120 USD for November 13.";
    let current = |path: &str, as_of: &str, digit: char| json!({"path": path, "sha256": digit.to_string().repeat(64), "as_of": as_of});
    let thread = unit(&json!({
        "thread_key": spend,
        "messages": [message(spend, "2026-11-13T09:00:00Z", "Bo Berg", "U0BO", spend_text)],
        "series": [
            {"name": "daily spend", "as_of": "2026-11-12", "value": 115, "unit": "USD",
             "current": [current("metrics/daily-spend-2026-11-11.md", "2026-11-11", '1'),
                         current("metrics/daily-spend-2026-11-12.md", "2026-11-12", '2')]},
            {"name": "weekly spend", "as_of": "2026-11-01", "value": 700, "unit": "USD",
             "current": [current("metrics/weekly-spend-2026-11-01.md", "2026-11-01", '3')]}
        ]
    }))?;
    let minted = |as_of: &str| {
        json!({
            "records": [],
            "new_records": [{
                "key": format!("daily-spend-{as_of}"), "type": "metric",
                "title": format!("Daily spend {as_of}"), "item": "Daily spend: 120 USD.",
                "owner": null, "owner_note": null, "date": null, "waiting_on": [],
                "state": "current", "name": "daily spend", "value": 120, "unit": "USD",
                "as_of": as_of,
                "quotes": [{"pointer": spend, "quote": "Daily spend: 120 USD for November 13."}]
            }],
            "dispositions": []
        })
    };
    let plan = render::plan(
        &thread,
        &parsed(&minted("2026-11-13"))?,
        &Config::default(),
        today()?,
    )?;
    let mut superseded: Vec<(&str, &str)> = plan
        .edits
        .iter()
        .map(|edit| (edit.path.as_str(), edit.sha256.as_str()))
        .collect();
    superseded.sort_unstable();
    // Each current record is put with its own hash.
    assert_eq!(
        superseded,
        vec![
            ("metrics/daily-spend-2026-11-11.md", "1".repeat(64).as_str()),
            ("metrics/daily-spend-2026-11-12.md", "2".repeat(64).as_str())
        ]
    );
    // Control: a new value older than a current one supersedes nothing newer than itself, and
    // is itself superseded by the newer value.
    let older = render::plan(
        &thread,
        &parsed(&minted("2026-11-10"))?,
        &Config::default(),
        today()?,
    )?;
    assert!(
        older
            .edits
            .iter()
            .all(|edit| edit.path != "metrics/daily-spend-2026-11-12.md"),
        "{older:?}"
    );
    let older_file = older.new.first().context("the older value")?;
    assert!(
        older_file.content.contains("\nstatus: superseded\n")
            && older_file
                .content
                .contains("\nsuperseded_by: \"metrics/daily-spend-2026-11-12.md\"\n"),
        "{}",
        older_file.content
    );
    let raw = "---\ntype: metric\nstatus: current\nname: daily spend\nvalue: 110\nunit: USD\nas_of: 2026-11-11\nquote: Daily spend\nsource: slack:C0EXAMPLE06/1794400000.000100\ntier: 3\n---\nSpend.\n";
    let edit = plan.edits.first().context("an edit")?;
    let written = render::apply(raw, edit)?;
    assert_eq!(
        written,
        raw.replace("status: current\n", "status: superseded\n",)
            .replace(
                "tier: 3\n---\n",
                "tier: 3\nsuperseded_by: \"metrics/daily-spend-2026-11-13.md\"\n---\n",
            )
    );
    Ok(())
}

/// Every status of the table is in its type's schema enum, decision `deferred` among them.
#[test]
fn every_status_of_the_table_is_in_its_schema_s_enum() -> Result<()> {
    assert!(
        inventory::status_table()
            .any(|(kind, state, status)| (kind, state, status)
                == ("decision", "deferred", "deferred"))
    );
    for (kind, text) in fixture_schemas()? {
        let schema: Value = parse_yaml(&text)?;
        let Some(allowed) = schema
            .pointer("/properties/status/enum")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (_, _, status) in inventory::status_table().filter(|(of, _, _)| *of == kind) {
            assert!(
                allowed.contains(&json!(status)),
                "{kind} {status} is not in {allowed:?}"
            );
        }
    }
    Ok(())
}

/// A meeting whose date has passed with no notes, transcript or cancellation of its own becomes
/// `unconfirmed`, with its body line, when the answer gives no state or `scheduled`; a `held` the
/// answer backs with a verified quote is a source read, and makes it `held`. No path makes it
/// `closed`.
#[test]
fn a_passed_meeting_with_no_notes_becomes_unconfirmed() -> Result<()> {
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let event_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "scheduled",
        (event, "Weekly sync"),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert("date".to_owned(), json!("2026-10-30"));
    }
    let meeting = unit(&json!({
        "thread_key": event,
        "messages": [{
            "pointer": event, "window": super::W1, "ts": "2026-10-28T09:00:00Z",
            "stream": "primary", "kind": "calendar", "author": "kim@example.com",
            "author_kind": "person", "title": "Weekly sync", "text": event_text,
            "new": true, "cited": false
        }],
        "records": [view]
    }))?;
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: scheduled\nquote: Weekly sync\nsource: gcal:primary/weeklysync0000_20261030T173000Z\ntier: 3\n---\n# Weekly sync\n";
    for (state, status) in [
        (None, "unconfirmed"),
        (Some("scheduled"), "unconfirmed"),
        (Some("held"), "held"),
    ] {
        let verdict = match state {
            None => json!({"id": "r1", "evidence": []}),
            Some(state) => json!({"id": "r1", "evidence": [], "state": state,
                                  "state_pointer": event, "state_quote": "Weekly sync"}),
        };
        let answer = json!({
            "records": [verdict],
            "new_records": [],
            "dispositions": [{"pointer": event, "reason": "already-recorded"}]
        });
        let written = edited(&meeting, &answer, raw)?;
        assert!(
            written.contains(&format!("\nstatus: {status}\n")),
            "{state:?}: {written}"
        );
        assert!(!written.contains("closed"), "{written}");
        assert_eq!(
            written.ends_with("\nDate passed; no source read shows it was held or cancelled.\n"),
            status == "unconfirmed",
            "{written}"
        );
    }
    Ok(())
}

/// Every place a Calendar event's words could land in a record: a row's outcome, a field's
/// `## Changes` line and the record's quotes. The rows and the change line are written, the
/// event is cited once in the record's `sources` list at tier 3, and no `quotes` entry names
/// it, so the single writer has nothing it cannot check. Controls: the same answer with a
/// colleague's Slack message in the event's place, and with a message of a kind no built-in
/// source has, each write the quote and no `sources` entry — only the Calendar event loses
/// its quote, and a build that reads an allowed list of kinds instead fails on the second.
#[test]
fn a_calendar_event_is_cited_in_the_sources_list_and_quoted_nowhere() -> Result<()> {
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let event_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com, bo@example.com";
    let reply = "slack:C0EXAMPLE01/1793003600.000100";
    let reply_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com, bo@example.com";
    // An external source, declared in `ctx.toml` with a kind of its own, which stores the text
    // it fetched and says so in its hello.
    let page = "notion:page/weekly-sync-0000";
    let page_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com, bo@example.com";
    let words = "Attendees: kim@example.com, bo@example.com";
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: held\nquotes:\n  - quote: \"Weekly sync agreed\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 2\n---\n# Weekly sync\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Kim | Draft the plan |\n";
    for (pointer, text, kind, quoted) in [
        (event, event_text, "calendar", false),
        (reply, reply_text, "slack", true),
        (page, page_text, "notion", true),
    ] {
        let mut view = record(
            "meetings/2026-10-30-weekly-sync.md",
            "meeting",
            "held",
            (pointer, "Weekly sync agreed"),
        );
        if let Some(object) = view.as_object_mut() {
            object.insert("date".to_owned(), json!("2026-10-30"));
            object.insert(
                "rows".to_owned(),
                json!([{"id": "a1", "text": "Kim | Draft the plan", "open": true}]),
            );
        }
        let meeting = unit(&json!({
            "thread_key": pointer,
            "messages": [{
                "pointer": pointer, "window": super::W1, "ts": "2026-10-28T09:00:00Z",
                "stream": "primary", "kind": kind, "author": "kim@example.com",
                "author_kind": "person", "title": "Weekly sync", "text": text,
                "new": true, "cited": false
            }],
            "records": [view]
        }))?;
        let answer = json!({
            "records": [{
                "id": "r1",
                "evidence": [{"pointer": pointer, "quote": words, "bears": "progress"}],
                "changes": [{"field": "attendees", "value": ["kim@example.com", "bo@example.com"],
                             "pointer": pointer, "quote": words}],
                "rows": [{"row": "a1", "outcome": "Drafted", "pointer": pointer, "quote": words}]
            }],
            "new_records": [],
            "dispositions": [{"pointer": pointer, "reason": "already-recorded"}]
        });
        let written = edited(&meeting, &answer, raw)?;
        // The row outcome and the change line are written whatever the source is.
        assert!(
            written.contains("| Kim | Draft the plan; outcome 2026-10-28: Drafted"),
            "{written}"
        );
        assert!(
            written.contains(&format!(
                "- 2026-10-28 attendees: \"{words}\" ({pointer})\n"
            )),
            "{written}"
        );
        assert_eq!(
            written.contains(&format!(
                "  - quote: \"{words}\"\n    source: \"{pointer}\"\n"
            )),
            quoted,
            "{written}"
        );
        assert_eq!(
            written.contains(&format!(
                "\nsources:\n  - pointer: \"{pointer}\"\n    tier: 3\n"
            )),
            !quoted,
            "{written}"
        );
        assert_eq!(findings(&written)?, Vec::<String>::new(), "{written}");
        // The same answer written again changes nothing.
        assert_eq!(edited(&meeting, &answer, &written)?, written);
    }
    Ok(())
}

/// A record whose `sources` field is written on one line — empty, or holding its entries —
/// is written again as a block that keeps the entries it had and names the event, so the
/// citation is never lost to the shape the record was in. A list this cannot write back
/// refuses the edit, which the extractor hands to the model, rather than write the record
/// with the event cited nowhere. Controls: a list that already names the event, as an entry
/// or as a plain string, keeps its bytes and gains nothing.
#[test]
fn an_inline_sources_list_is_written_again_with_the_event() -> Result<()> {
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let event_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com, bo@example.com";
    let words = "Attendees: kim@example.com, bo@example.com";
    let other = "notion:page/other-0000";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "held",
        (event, "Weekly sync agreed"),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert("date".to_owned(), json!("2026-10-30"));
    }
    let meeting = unit(&json!({
        "thread_key": event,
        "messages": [{
            "pointer": event, "window": super::W1, "ts": "2026-10-28T09:00:00Z",
            "stream": "primary", "kind": "calendar", "author": "kim@example.com",
            "author_kind": "person", "title": "Weekly sync", "text": event_text,
            "new": true, "cited": false
        }],
        "records": [view]
    }))?;
    let answer = json!({
        "records": [{
            "id": "r1",
            "evidence": [{"pointer": event, "quote": words, "bears": "progress"}],
            "changes": [{"field": "attendees", "value": ["kim@example.com", "bo@example.com"],
                         "pointer": event, "quote": words}]
        }],
        "new_records": [],
        "dispositions": [{"pointer": event, "reason": "already-recorded"}]
    });
    let head = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: held\n";
    let tail = "---\n# Weekly sync\n";
    for (field, kept) in [
        ("sources: []\n".to_owned(), String::new()),
        (
            format!("sources: [{{pointer: \"{other}\", tier: 2}}]\n"),
            format!("  - pointer: \"{other}\"\n    tier: 2\n"),
        ),
    ] {
        let raw = format!("{head}{field}{tail}");
        let written = edited(&meeting, &answer, &raw)?;
        assert!(
            written.contains(&format!(
                "sources:\n{kept}  - pointer: \"{event}\"\n    tier: 3\n"
            )),
            "{written}"
        );
        assert_eq!(findings(&written)?, Vec::<String>::new(), "{written}");
        assert_eq!(edited(&meeting, &answer, &written)?, written);
    }
    let listed = format!("sources: [{{pointer: \"{event}\", tier: 3}}]\n");
    let written = edited(&meeting, &answer, &format!("{head}{listed}{tail}"))?;
    assert!(written.contains(&listed), "{written}");
    // A plain string names its pointer, so the event it names is not cited a second time.
    let string_entry = format!("sources:\n  - \"{event}\"\n");
    let written = edited(&meeting, &answer, &format!("{head}{string_entry}{tail}"))?;
    assert!(written.contains(&string_entry), "{written}");
    assert!(!written.contains("  - pointer:"), "{written}");
    // A list of strings naming something else is one no record can carry with the event added
    // to it, so the edit is refused instead.
    let raw = format!("{head}sources:\n  - \"{other}\"\n{tail}");
    assert!(edited(&meeting, &answer, &raw).is_err(), "{raw}");
    Ok(())
}

/// A passed meeting already `held` stays `held` when the thread at hand holds none of its notes:
/// only `scheduled`, `open` or no status is demoted. Control: the same meeting `scheduled` becomes
/// `unconfirmed` (`a_passed_meeting_with_no_notes_becomes_unconfirmed`), and a build that also
/// demotes `held` fails here.
#[test]
fn a_passed_held_meeting_stays_held() -> Result<()> {
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let event_text = "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC\nAttendees: kim@example.com";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "held",
        (event, "Weekly sync"),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert("date".to_owned(), json!("2026-10-30"));
    }
    let meeting = unit(&json!({
        "thread_key": event,
        "messages": [{
            "pointer": event, "window": super::W1, "ts": "2026-10-28T09:00:00Z",
            "stream": "primary", "kind": "calendar", "author": "kim@example.com",
            "author_kind": "person", "title": "Weekly sync", "text": event_text,
            "new": true, "cited": false
        }],
        "records": [view]
    }))?;
    for verdict in [
        json!({"id": "r1", "evidence": []}),
        json!({"id": "r1", "evidence": [], "state": "held"}),
    ] {
        let answer = json!({
            "records": [verdict],
            "new_records": [],
            "dispositions": [{"pointer": event, "reason": "already-recorded"}]
        });
        let plan = render::plan(&meeting, &parsed(&answer)?, &Config::default(), today()?)?;
        assert_eq!(plan.edits, Vec::new(), "{answer}");
    }
    Ok(())
}

/// A new decision carries `decided_by` when the answer gives it, and passes its schema.
#[test]
fn a_new_decision_carries_decided_by() -> Result<()> {
    let question = question_unit()?;
    let answer = json!({
        "records": [{"id": "r1", "evidence": []}],
        "new_records": [{
            "key": "launch-decision", "type": "decision", "title": "The launch is November 12",
            "item": "The widget release launches on November 12.", "owner": null,
            "owner_note": null, "date": null, "waiting_on": [], "decided_by": "Kim Lee",
            "state": "decided", "quotes": [{"pointer": REPLY, "quote": ANSWER}]
        }],
        "dispositions": [{"pointer": ROOT, "reason": "already-recorded"}]
    });
    let plan = render::plan(&question, &parsed(&answer)?, &Config::default(), today()?)?;
    let content = plan
        .new
        .iter()
        .find(|file| file.path == "decisions/launch-decision.md")
        .map(|file| file.content.clone())
        .context("no new decision")?;
    assert!(content.contains("\ndecided_by: \"Kim Lee\"\n"), "{content}");
    assert_eq!(findings(&content)?, Vec::<String>::new(), "{content}");
    Ok(())
}

/// The notes of the 30th's meeting, a Gemini file.
const NOTES: &str = "drive:1notes000000000000000000000";

/// A meeting record view dated `date` with `status`, citing its event and `cited`, and the
/// server's `notes_stored` for it.
fn meeting_view(date: &str, status: &str, cited: &str, stored: bool) -> Value {
    let event = format!(
        "gcal:primary/weeklysync0000_{}T173000Z",
        date.replace('-', "")
    );
    let mut view = record(
        &format!("meetings/{date}-weekly-sync.md"),
        "meeting",
        status,
        (&event, "Weekly sync"),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert("date".to_owned(), json!(date));
        object.insert("other_quotes".to_owned(), json!([cited]));
        object.insert("notes_stored".to_owned(), json!(stored));
    }
    view
}

/// The 30th's notes as a message of the unit, not new.
fn notes_message() -> Value {
    json!({
        "pointer": NOTES, "window": super::W1, "ts": "2026-10-30T18:40:00Z", "stream": "drive",
        "kind": "drive", "author": "Kim Lee", "author_kind": "person",
        "title": "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
        "text": "\u{feff}Please rate these notes\nShip the beta on Monday.", "new": false,
        "cited": true
    })
}

/// A meeting record's text, dated `date`, with `status`.
fn meeting_raw(date: &str, status: &str) -> String {
    format!("---\ntype: meeting\ntitle: Weekly sync {date}\ndate: {date}\nattendees:\n  - kim@example.com\nstatus: {status}\n---\n# Weekly sync\n")
}

/// An earlier meeting onto which the 30th's notes wrote a row outcome cites those notes, but
/// they are not its own: their date is not its date, so the server gives `notes_stored: false`
/// and the meeting does not become `held` on the notes thread's next run; with its date passed
/// and status `open`, it is `unconfirmed`. Control: a build that counts any cited generated
/// pointer as the meeting's own notes makes it `held`.
#[test]
fn an_earlier_meeting_is_not_held_by_a_later_meeting_s_notes() -> Result<()> {
    let mut earlier = meeting_view("2026-10-23", "open", NOTES, false);
    if let Some(quotes) = earlier.get_mut("quotes").and_then(Value::as_array_mut) {
        quotes.push(json!({"pointer": NOTES, "quote": "Ship the beta on Monday."}));
    }
    let thread = unit(&json!({
        "thread_key": NOTES,
        "messages": [notes_message()],
        "records": [earlier]
    }))?;
    let answer =
        json!({"records": [{"id": "r1", "evidence": []}], "new_records": [], "dispositions": []});
    let written = edited(&thread, &answer, &meeting_raw("2026-10-23", "open"))?;
    assert!(written.contains("\nstatus: unconfirmed\n"), "{written}");
    assert!(!written.contains("\nstatus: held\n"), "{written}");
    Ok(())
}

/// An `open` meeting whose own notes the store holds is `held`, though the cited budget left
/// their excerpt out of the unit: the server reads `notes_stored` from the store. Control: a
/// build that reads notes from the excerpts finds none and makes it `unconfirmed`.
#[test]
fn a_meeting_whose_own_notes_are_stored_but_not_excerpted_is_held() -> Result<()> {
    let event = "gcal:primary/weeklysync0000_20261030T173000Z";
    let thread = unit(&json!({
        "thread_key": event,
        "messages": [{
            "pointer": event, "window": super::W1, "ts": "2026-10-28T09:00:00Z",
            "stream": "primary", "kind": "calendar", "author": "kim@example.com",
            "author_kind": "person", "title": "Weekly sync",
            "text": "Weekly sync\nWhen: 2026-10-30 17:30 to 18:00 UTC", "new": false, "cited": true
        }],
        "records": [meeting_view("2026-10-30", "open", NOTES, true)],
        "cited_omitted": 1
    }))?;
    let answer =
        json!({"records": [{"id": "r1", "evidence": []}], "new_records": [], "dispositions": []});
    let written = edited(&thread, &answer, &meeting_raw("2026-10-30", "open"))?;
    assert!(written.contains("\nstatus: held\n"), "{written}");
    assert!(!written.contains("Date passed"), "{written}");
    Ok(())
}

/// A held meeting whose own notes are stored keeps `held`: no verified quote that gives another
/// state, `cancelled` among them, demotes it. One without stored notes got `held` from a quote,
/// so a newer verified quote changes it like any record, here to `scheduled` when the meeting
/// was moved. Controls: a build that lets any quoted state win demotes the first; one that
/// takes a quoted `cancelled` before the notes cancels it; one that keeps every `held` meeting
/// `held` leaves the second.
#[test]
fn a_held_meeting_keeps_held_with_its_notes_stored_and_changes_by_a_quote_without() -> Result<()> {
    let quoted = |state: &str| {
        json!({
            "records": [{"id": "r1", "evidence": [], "state": state,
                         "state_pointer": NOTES, "state_quote": "Ship the beta on Monday."}],
            "new_records": [],
            "dispositions": []
        })
    };
    for (date, stored, state, status) in [
        ("2026-10-30", true, "unconfirmed", "held"),
        ("2026-10-30", true, "cancelled", "held"),
        ("2026-10-30", true, "scheduled", "held"),
        ("2027-01-15", false, "scheduled", "scheduled"),
    ] {
        let thread = unit(&json!({
            "thread_key": NOTES,
            "messages": [notes_message()],
            "records": [meeting_view(date, "held", NOTES, stored)]
        }))?;
        let raw = meeting_raw(date, "held");
        let written = render::plan(
            &thread,
            &parsed(&quoted(state))?,
            &Config::default(),
            today()?,
        )?
        .edits
        .first()
        .map(|edit| render::apply(&raw, edit))
        .transpose()?
        .unwrap_or_else(|| raw.clone());
        assert!(
            written.contains(&format!("\nstatus: {status}\n")),
            "{date} {state}: {written}"
        );
    }
    Ok(())
}

/// A meeting marked `unconfirmed` with its transcript already cited keeps that status when the
/// transcript's thread is read again, whether the answer gives no state or quotes `held` or
/// `scheduled` from that transcript, and also when join 3 finds the meeting by it: here a
/// transcript of eleven seconds and one person. Notes the record does not cite yet make it
/// `held`, by a quote or by join 3 alone, and so does the same transcript for a record that is
/// only `scheduled`. Control: a build without the rule makes the first four `held`.
#[test]
fn an_unconfirmed_meeting_is_held_only_by_a_message_it_does_not_cite() -> Result<()> {
    let elsewhere = "drive:1othernotes0000000000000000";
    let silent = json!({"id": "r1", "evidence": []});
    let quoted = |state: &str| {
        json!({"id": "r1", "evidence": [], "state": state,
               "state_pointer": NOTES, "state_quote": "Ship the beta on Monday."})
    };
    let own = json!([{"join": "series", "message": NOTES, "meeting": "own",
                      "event": "gcal:primary/weeklysync0000_20261030T173000Z"}]);
    for (present, cited, stored, found, verdict, status) in [
        (
            "unconfirmed",
            NOTES,
            true,
            false,
            silent.clone(),
            "unconfirmed",
        ),
        (
            "unconfirmed",
            NOTES,
            true,
            false,
            quoted("held"),
            "unconfirmed",
        ),
        (
            "unconfirmed",
            NOTES,
            true,
            false,
            quoted("scheduled"),
            "unconfirmed",
        ),
        (
            "unconfirmed",
            NOTES,
            true,
            true,
            silent.clone(),
            "unconfirmed",
        ),
        (
            "unconfirmed",
            NOTES,
            true,
            false,
            quoted("cancelled"),
            "cancelled",
        ),
        (
            "unconfirmed",
            elsewhere,
            false,
            false,
            quoted("held"),
            "held",
        ),
        (
            "unconfirmed",
            elsewhere,
            false,
            true,
            silent.clone(),
            "held",
        ),
        ("scheduled", NOTES, true, false, silent.clone(), "held"),
        ("scheduled", NOTES, true, false, quoted("held"), "held"),
    ] {
        let mut view = meeting_view("2026-10-30", present, cited, stored);
        let mut message = notes_message();
        if let (true, Some(view), Some(message)) =
            (found, view.as_object_mut(), message.as_object_mut())
        {
            view.insert("found_by".to_owned(), own.clone());
            message.insert("new".to_owned(), json!(true));
        }
        let given = if found { "candidates" } else { "records" };
        let mut thread = json!({"thread_key": NOTES, "messages": [message], "records": []});
        if let Some(thread) = thread.as_object_mut() {
            thread.insert(given.to_owned(), json!([view]));
        }
        let answer = json!({"records": [verdict], "new_records": [], "dispositions": []});
        let raw = meeting_raw("2026-10-30", present);
        let plan = render::plan(
            &unit(&thread)?,
            &parsed(&answer)?,
            &Config::default(),
            today()?,
        )?;
        let edit = plan.edits.first();
        let written = edit.map_or(Ok(raw.clone()), |edit| render::apply(&raw, edit))?;
        assert!(
            written.contains(&format!("\nstatus: {status}\n")),
            "{present} citing {cited}, found {found}, {verdict}: {written}"
        );
    }
    Ok(())
}

/// A record written with a byte-order mark and CRLF line ends, which the tree reads, is edited
/// as one written without them: the edit lands, the mark and the line ends are kept, and the
/// same verdict again changes nothing. A build whose frontmatter split handles neither refuses
/// the record, and the thread is then held.
#[test]
fn a_record_with_a_byte_order_mark_and_crlf_line_ends_is_edited() -> Result<()> {
    let question = question_unit()?;
    let raw = format!("\u{feff}{}", QUESTION_RAW.replace('\n', "\r\n"));
    let once = edited(&question, &answered(), &raw)?;
    assert!(once.starts_with("\u{feff}---\r\n"), "{once:?}");
    assert!(once.contains("\r\nstatus: answered\r\n"), "{once:?}");
    assert!(
        !once.replace("\r\n", "").contains('\n'),
        "a bare LF: {once:?}"
    );
    assert_eq!(edited(&question, &answered(), &once)?, once);
    Ok(())
}
