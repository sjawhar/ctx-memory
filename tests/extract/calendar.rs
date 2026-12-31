//! A Calendar thread. ctx renders an event's text from the event, so no source stores those
//! words and nothing can check a quote of them: the single writer refuses a record that makes
//! one. The extractor cites the event in the record's `sources` list instead, and still writes
//! what the thread changes.

use anyhow::Result;
use serde_json::{json, Value};

use super::{outcome, slack, World};

/// The window the event and the message that asked for it are in. Its end is after the event
/// starts, so the window holds the event as a message of its own.
const W: &str = "20261031T120000Z-0000";
/// The Calendar event of the weekly sync, which is the thread.
const EVENT: &str = "gcal:primary/weeklysync0000_20261030T173000Z";
/// The event's text, as ctx renders it from the event.
const EVENT_TEXT: &str = "When: 2026-10-30T17:30:00Z to 2026-10-30T18:00:00Z\nAttendees: Kim Lee <kim@example.com>, Bo Chen <bo@example.com>";
/// Words of the rendered event an answer quotes.
const EVENT_QUOTE: &str = "Attendees: Kim Lee <kim@example.com>";
/// A colleague's message that asked for the sync, which the meeting record quotes.
const ASK: &str = "slack:C0EXAMPLE01/1793000000.000100";
const ASK_TEXT: &str = "We will hold the weekly sync on Friday afternoon.";
const ASK_QUOTE: &str = "We will hold the weekly sync on Friday";
const MEETING: &str = "meetings/2026-10-30-weekly-sync.md";
/// The meeting the event is of: scheduled, naming its event, and quoting the Slack message a
/// source does store, never the event.
const MEETING_TEXT: &str = "---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - \"kim@example.com\"\nevent: \"gcal:primary/weeklysync0000_20261030T173000Z\"\nquotes:\n  - quote: \"We will hold the weekly sync on Friday\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 2\n---\n# Weekly sync\n";

/// The event as a window record, beside the Slack message the meeting record quotes.
fn calendar_window(world: &World) -> Result<()> {
    world.window(
        W,
        &[
            (
                "calendar",
                json!({
                    "pointer": EVENT, "stream": "primary", "ts": "2026-10-30T17:30:00Z",
                    "label": "primary", "author": "Kim Lee", "author_id": "kim@example.com",
                    "title": "Weekly sync", "text": EVENT_TEXT,
                    "aliases": ["weeklysync0000_20261030T173000Z"]
                }),
            ),
            (
                "slack",
                slack(ASK, "2026-10-28T09:00:00Z", "Kim Lee", "U0KIM", ASK_TEXT),
            ),
        ],
    )
}

/// The answer the event's thread gets: the event bears on the meeting, and names who attends.
fn from_the_event() -> Value {
    json!({
        "records": [{
            "id": "r1",
            "evidence": [{"pointer": EVENT, "quote": EVENT_QUOTE, "bears": "progress"}],
            "changes": [{
                "field": "attendees", "value": ["kim@example.com", "bo@example.com"],
                "pointer": EVENT, "quote": EVENT_QUOTE
            }]
        }],
        "new_records": [],
        "dispositions": []
    })
}

/// A meeting record that quotes the event, as a writer could send one by hand.
fn quoting_the_event() -> String {
    format!("---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - \"kim@example.com\"\nquotes:\n  - quote: \"{EVENT_QUOTE}\"\n    source: \"{EVENT}\"\n    tier: 3\n---\n# Weekly sync\n")
}

/// Puts `content` at `path` as another writer would, and the server's answer.
fn put_by_hand(world: &World, path: &str, content: &str) -> Result<(u16, Value)> {
    world.post(
        "/v1/records/change",
        &json!({
            "deletes": [],
            "puts": [{"path": path, "expect_sha256": "absent", "content": content}],
            "session": "control"
        }),
    )
}

/// An answer that quotes the event writes the meeting's status, the field the event changed
/// and its `## Changes` line, and cites the event in the record's `sources` list at the tier a
/// Calendar event's words take, with no `quotes` entry of it: nothing the single writer cannot
/// check is written as a quote. Control: the same record sent by hand with that quote in its
/// `quotes` list is refused `unchecked`, so the writer's check still catches one.
#[test]
fn a_calendar_thread_writes_its_changes_and_cites_the_event_with_no_quote_claim() -> Result<()> {
    let mut world = World::new("extract-calendar-quote")?;
    calendar_window(&world)?;
    world.record(MEETING, MEETING_TEXT)?;
    world.start()?;

    let (status, refused) = put_by_hand(&world, "meetings/by-hand.md", &quoting_the_event())?;
    assert_eq!(status, 422, "{refused}");
    let refused = refused.to_string();
    assert!(
        refused.contains("unchecked") && refused.contains(EVENT),
        "{refused}"
    );

    world.model.answer(&from_the_event())?;
    let output = world.extract(&["--session", "test-run", EVENT])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{output:?}");
    assert_eq!(outcome(&output, EVENT)?, "written", "{output:?}");
    let record = world.read(MEETING)?;
    // A meeting whose date passed with nothing showing it was held becomes `unconfirmed`, and
    // says so in its body; the field the event changed is written with its `## Changes` line.
    assert!(record.contains("\nstatus: unconfirmed\n"), "{record}");
    assert!(
        record.contains("\nDate passed; no source read shows it was held or cancelled.\n"),
        "{record}"
    );
    assert!(
        record.contains("\nattendees:\n  - \"kim@example.com\"\n  - \"bo@example.com\"\n"),
        "{record}"
    );
    assert!(
        record.contains(&format!(
            "- 2026-10-30 attendees: \"{EVENT_QUOTE}\" ({EVENT})\n"
        )),
        "{record}"
    );
    // The event is cited at its tier, and quoted nowhere: no `quotes` entry names it.
    assert!(
        record.contains(&format!(
            "\nsources:\n  - pointer: \"{EVENT}\"\n    tier: 3\n"
        )),
        "{record}"
    );
    assert!(
        !record.contains(&format!("source: \"{EVENT}\"")),
        "{record}"
    );
    // The quote the record already made of a source that stores its words is untouched.
    assert!(
        record.contains(&format!(
            "  - quote: \"{ASK_QUOTE}\"\n    source: \"{ASK}\"\n    tier: 2\n"
        )),
        "{record}"
    );
    Ok(())
}

/// A meeting minted from a Calendar event alone is written, with the event in its `sources`
/// list and in its `event` field and no `quotes` list: its type's schema takes the source list
/// as the record's provenance. Control: the same record sent by hand, with the event quoted
/// instead, is refused.
#[test]
fn a_meeting_minted_from_a_calendar_event_cites_it_in_its_sources() -> Result<()> {
    let mut world = World::new("extract-calendar-mint")?;
    calendar_window(&world)?;
    world.start()?;

    let (status, refused) = put_by_hand(&world, "meetings/by-hand.md", &quoting_the_event())?;
    assert_eq!(status, 422, "{refused}");

    world.model.answer(&json!({
        "records": [],
        "new_records": [{
            "key": "2026-10-30-weekly-sync", "type": "meeting",
            "title": "Weekly sync 2026-10-30", "item": "The weekly sync of the release team.",
            "state": "scheduled", "date": "2026-10-30",
            "attendees": ["kim@example.com", "bo@example.com"], "event": EVENT,
            "quotes": [{"pointer": EVENT, "quote": EVENT_QUOTE}]
        }],
        "dispositions": []
    }))?;
    let output = world.extract(&["--session", "test-run", EVENT])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(outcome(&output, EVENT)?, "written", "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{output:?}");
    let record = world.read(MEETING)?;
    assert!(
        record.contains(&format!("\nevent: \"{EVENT}\"\n")),
        "{record}"
    );
    assert!(
        record.contains(&format!(
            "\nsources:\n  - pointer: \"{EVENT}\"\n    tier: 3\n"
        )),
        "{record}"
    );
    assert!(!record.contains("\nquotes:\n"), "{record}");
    assert!(!record.contains(EVENT_QUOTE), "{record}");
    Ok(())
}

/// Gemini's notes of the weekly sync, which name the event by its title and time.
const NOTES: &str = "drive:1WeeklySyncNotesExample0000";
const NOTES_TEXT: &str = "Kim Lee and Bo Chen agreed to freeze the release branch on Monday.";
const NOTES_QUOTE: &str = "agreed to freeze the release branch on Monday";
/// The tool the call for an answer forces; the check of its statuses forces another.
const TOOL: &str = "submit_verdicts";

/// The notes, titled `title`, in a window with the event.
fn notes_window(world: &World, title: &str) -> Result<()> {
    world.window(
        W,
        &[
            (
                "calendar",
                json!({
                    "pointer": EVENT, "stream": "primary", "ts": "2026-10-30T17:30:00Z",
                    "label": "primary", "author": "Kim Lee", "author_id": "kim@example.com",
                    "title": "Weekly sync", "text": EVENT_TEXT,
                    "aliases": ["weeklysync0000_20261030T173000Z"]
                }),
            ),
            (
                "drive",
                json!({
                    "pointer": NOTES, "stream": "drive", "ts": "2026-10-30T18:05:00Z",
                    "label": "application/vnd.google-apps.document", "author": "Kim Lee",
                    "author_id": "kim@example.com", "title": title, "text": NOTES_TEXT
                }),
            ),
        ],
    )
}

/// A meeting minted from its notes takes the event ctx matched the notes to, whatever the model
/// gives as `event`: the unit shows the model no address of an event that no record cites, and a
/// record whose `event` is no address fails its type's schema. Notes that match no event make a
/// record with no `event`. The commitment beside it is written from the first answer, though it names
/// a row of the meeting, which has none yet.
#[test]
fn a_meeting_minted_from_its_notes_takes_the_event_they_match() -> Result<()> {
    for (name, title, given, event) in [
        (
            "matched",
            "Weekly sync - 2026/10/30 10:30 PDT - Notes by Gemini",
            "Weekly sync",
            Some(EVENT),
        ),
        (
            "left-empty",
            "Weekly sync - 2026/10/30 10:30 PDT - Notes by Gemini",
            "",
            Some(EVENT),
        ),
        (
            "unmatched",
            "Another sync - 2026/10/30 10:30 PDT - Notes by Gemini",
            "Another sync",
            None,
        ),
    ] {
        let mut world = World::new(&format!("extract-notes-mint-{name}"))?;
        notes_window(&world, title)?;
        world.start()?;
        world.model.answer(&json!({
            "records": [],
            "new_records": [{
                "key": "2026-10-30-weekly-sync", "type": "meeting",
                "title": "Weekly sync 2026-10-30", "item": "The weekly sync of the release team.",
                "state": "held", "date": "2026-10-30", "attendees": ["Kim Lee", "Bo Chen"],
                "event": given, "quotes": [{"pointer": NOTES, "quote": NOTES_QUOTE}]
            }, {
                "key": "freeze-the-release-branch", "type": "commitment",
                "title": "Freeze the release branch", "item": "Freeze the release branch.",
                "owner": "Kim Lee", "state": "open",
                "from_row": {"id": "2026-10-30-weekly-sync", "row": "a1"},
                "quotes": [{"pointer": NOTES, "quote": NOTES_QUOTE}]
            }],
            "dispositions": []
        }))?;

        let output = world.extract(&["--session", "test-run", NOTES])?;

        assert_eq!(output.exit_code, 0, "{name}: {output:?}");
        assert_eq!(outcome(&output, NOTES)?, "written", "{name}: {output:?}");
        let answers = world
            .model
            .requests()?
            .iter()
            .filter(|(_, request)| request.pointer("/tool_choice/name") == Some(&json!(TOOL)))
            .count();
        assert_eq!(answers, 1, "{name}: {output:?}");
        assert!(
            world
                .read("commitments/freeze-the-release-branch.md")?
                .contains(NOTES_QUOTE),
            "{name}"
        );
        let record = world.read(MEETING)?;
        let lines =
            event.map(|event| format!("\nevent: \"{event}\"\nseries: \"weeklysync0000\"\n"));
        match lines {
            Some(lines) => assert!(record.contains(&lines), "{name}: {record}"),
            None => assert!(
                !record.contains("\nevent:") && !record.contains("\nseries:"),
                "{name}: {record}"
            ),
        }
    }
    Ok(())
}
