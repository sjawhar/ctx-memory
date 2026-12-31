//! The three joins of `ctx thread --unit`: the records of other threads a new message brings in.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{array, github, message, paths, slack_post, with, Fixture, ISSUE};

fn commitment(status: &str, due: &str, cites: &str) -> String {
    format!(
        "---\ntype: commitment\nstatus: {status}\nowner: Ana\nwhat: Post the update.\ndue: {due}\nsource: {cites}\n---\nPromised in {cites}.\n"
    )
}

/// Join 1: a record that cites a post its author wrote in the same channel, and names a day on
/// or before the new message's, is a candidate. Another day before, another author, another
/// channel, a closed record and the thirteenth by newest cited post are not.
#[allow(
    clippy::too_many_lines,
    reason = "one fixture of fourteen records, each a case the join must take or leave"
)]
#[test]
fn join_one_finds_the_same_authors_record_in_the_same_channel_on_or_after_its_day() -> Result<()> {
    let f = Fixture::new()?;
    let post = |ts: &str, at: &str, author: &str, id: &str| {
        slack_post("C0EXAMPLE02", ts, at, author, id, "An update.")
    };
    let mut old = vec![
        (
            "slack",
            post("1793000200.000100", "2026-10-20T10:00:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000150.000100", "2026-10-20T09:50:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000001.000100", "2026-10-20T08:00:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000300.000100", "2026-10-20T10:30:00Z", "Bo", "U0BO"),
        ),
        (
            "slack",
            slack_post(
                "C0EXAMPLE03",
                "1793000400.000100",
                "2026-10-20T09:00:00Z",
                "Ana",
                "U0ANA",
                "Elsewhere.",
            ),
        ),
    ];
    let a = |ts: &str| format!("slack:C0EXAMPLE02/{ts}");
    f.record(
        "commitments/due-today.md",
        &commitment("open", "2026-10-30", &a("1793000200.000100")),
    )?;
    f.record(
        "commitments/due-earlier.md",
        &commitment("open", "2026-10-29", &a("1793000150.000100")),
    )?;
    f.record(
        "commitments/due-tomorrow.md",
        &commitment("open", "2026-10-31", &a("1793000200.000100")),
    )?;
    f.record(
        "commitments/other-author.md",
        &commitment("open", "2026-10-29", &a("1793000300.000100")),
    )?;
    f.record(
        "commitments/other-channel.md",
        &commitment("open", "2026-10-29", "slack:C0EXAMPLE03/1793000400.000100"),
    )?;
    f.record(
        "commitments/closed.md",
        &commitment("completed", "2026-10-29", &a("1793000150.000100")),
    )?;
    f.record(
        "commitments/past-the-cap.md",
        &commitment("open", "2026-10-29", &a("1793000001.000100")),
    )?;
    let mut expected = vec![
        "commitments/due-today.md".to_owned(),
        "commitments/due-earlier.md".to_owned(),
    ];
    for n in (1..=10).rev() {
        let ts = format!("1793000{:03}.000100", n * 10);
        let at = format!("2026-10-20T09:{:02}:00Z", n * 4);
        old.push(("slack", post(&ts, &at, "Ana", "U0ANA")));
        let path = format!("commitments/filler-{n:02}.md");
        f.record(&path, &commitment("open", "2026-10-29", &a(&ts)))?;
        expected.push(path);
    }
    f.window("20261021T100000Z-0000", &old)?;
    f.marker("20261021T100000Z-0000")?;
    let new = "slack:C0EXAMPLE02/1793372400.000100";
    f.window(
        "20261030T160000Z-0000",
        &[(
            "slack",
            slack_post(
                "C0EXAMPLE02",
                "1793372400.000100",
                "2026-10-30T15:00:00Z",
                "Ana",
                "U0ANA",
                "Today's update: done.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(new, &[])?;
    assert_eq!(paths(&unit, "candidates")?, expected, "{unit}");
    for candidate in array(&unit, "candidates")? {
        assert_eq!(
            candidate.pointer("/found_by/0"),
            Some(&json!({ "join": "author", "message": new })),
            "{candidate}"
        );
    }
    Ok(())
}

/// Join 2: a new message that names an item a record cites — `owner/repo#N`, a GitHub link, a
/// Slack link, or a key a record's `tracked_by` names — makes that record a candidate.
#[test]
fn join_two_finds_the_records_of_the_items_a_new_message_names() -> Result<()> {
    let f = Fixture::new()?;
    f.window(
        "20261102T100000Z-0000",
        &[
            (
                "github",
                github(ISSUE, "issue", "2026-11-01T09:00:00Z", "ada", "A crash."),
            ),
            (
                "github",
                github(
                    "github:example-org/gears#9",
                    "issue",
                    "2026-11-01T09:00:00Z",
                    "ada",
                    "Gears.",
                ),
            ),
            (
                "slack",
                slack_post(
                    "C0EXAMPLE04",
                    "1793000500.000100",
                    "2026-11-01T09:00:00Z",
                    "Bo",
                    "U0BO",
                    "A plan.",
                ),
            ),
        ],
    )?;
    let question = |source: &str, extra: &str| {
        format!("---\ntype: question\nstatus: open\nquestion: Is it done?\nsource: {source}\n{extra}---\nAsked.\n")
    };
    f.record("questions/widgets.md", &question(ISSUE, ""))?;
    f.record(
        "questions/gears.md",
        &question("github:example-org/gears#9", ""),
    )?;
    f.record(
        "questions/plan.md",
        &question("slack:C0EXAMPLE04/1793000500.000100", ""),
    )?;
    // The tracked record cites a post the new message does not name, so only its `tracked_by`
    // key can find it.
    f.record(
        "questions/tracked.md",
        &question(
            "slack:C0EXAMPLE04/1793000600.000100",
            "tracked_by: [\"EXAMPLE-42\"]\n",
        ),
    )?;
    f.record(
        "questions/unnamed.md",
        &question("github:example-org/gears#10", ""),
    )?;
    let new = "slack:C0EXAMPLE05/1793372400.000100";
    f.window(
        "20261103T100000Z-0000",
        &[(
            "slack",
            slack_post(
                "C0EXAMPLE05",
                "1793372400.000100",
                "2026-11-03T09:00:00Z",
                "Bo",
                "U0BO",
                "Fixed example-org/widgets#7; see https://github.com/example-org/gears/issues/9 and https://example.slack.com/archives/C0EXAMPLE04/p1793000500000100 (EXAMPLE-42).",
            ),
        )],
    )?;
    let (unit, _) = f.unit(new, &[])?;
    let mut found = paths(&unit, "candidates")?;
    found.sort();
    assert_eq!(
        found,
        vec![
            "questions/gears.md".to_owned(),
            "questions/plan.md".to_owned(),
            "questions/tracked.md".to_owned(),
            "questions/widgets.md".to_owned(),
        ],
        "{unit}"
    );
    for candidate in array(&unit, "candidates")? {
        assert_eq!(
            candidate.pointer("/found_by/0/join"),
            Some(&json!("reference"))
        );
    }
    Ok(())
}

/// Join 2 in a GitHub message, whose stream is `github:owner/repo`: `#7` is item 7 of that
/// repository, as GitHub links it. In another repository's message it is that repository's item,
/// in a Slack post it is none, a link's label names what the link does, and neither `step#7` nor
/// `#70` is `#7`.
#[test]
fn join_two_reads_a_bare_number_as_an_item_of_the_messages_own_repository() -> Result<()> {
    let widgets = "github:example-org/widgets#8/comment/801";
    let gears = "github:example-org/gears#9/comment/901";
    let slack = "slack:C0EXAMPLE05/1793372400.000100";
    let at = "2026-11-03T09:00:00Z";
    let comment = |pointer: &str, stream: &str, text: &str| {
        with(
            message(pointer, stream, at, "ada", text),
            &json!({ "label": "comment" }),
        )
    };
    let post = |text: &str| slack_post("C0EXAMPLE05", "1793372400.000100", at, "Bo", "U0BO", text);
    let own = |text: &str| {
        (
            "github",
            comment(widgets, "github:example-org/widgets", text),
        )
    };
    let cases = [
        (widgets, own("Follow-ups from #7 (ticket 12)."), true),
        (widgets, own("(#7) is merged."), true),
        (widgets, own("#7"), true),
        (widgets, own("See step#7 and #70."), false),
        (
            widgets,
            own("Same as [#7](https://github.com/example-org/gears/issues/7)."),
            false,
        ),
        (
            widgets,
            own("See [#7](https://github.com/example-org/widgets/issues/7)."),
            true,
        ),
        (
            gears,
            (
                "github",
                comment(gears, "github:example-org/gears", "Follow-ups from #7."),
            ),
            false,
        ),
        (slack, ("slack", post("Follow-ups from #7.")), false),
    ];
    for (key, new, joins) in cases {
        let f = Fixture::new()?;
        f.window(
            "20261102T100000Z-0000",
            &[(
                "github",
                github(ISSUE, "issue", "2026-11-01T09:00:00Z", "grace", "A crash."),
            )],
        )?;
        f.record(
            "questions/widgets.md",
            &format!("---\ntype: question\nstatus: open\nquestion: Is it done?\nsource: {ISSUE}\n---\nAsked.\n"),
        )?;
        let shown = new.1.to_string();
        f.window("20261103T100000Z-0000", &[new])?;
        let (unit, _) = f.unit(key, &[])?;
        if joins {
            assert_eq!(
                paths(&unit, "candidates")?,
                vec!["questions/widgets.md".to_owned()],
                "{shown}"
            );
            assert_eq!(
                unit.pointer("/candidates/0/found_by"),
                Some(&json!([{ "join": "reference", "message": key }])),
                "{shown}"
            );
        } else {
            assert!(array(&unit, "candidates")?.is_empty(), "{shown}: {unit}");
        }
    }
    Ok(())
}

/// Every message that fires join 1 or join 2 is recorded, not only the first: Ana's post and
/// her later reply in its thread both fire join 1 for the record of her earlier post in the
/// channel, and both name the issue, so both fire join 2 for the issue's record. Check 5 lets
/// each message that found a candidate change it, so a build that records only the first
/// firing message refuses a state change from the later one.
#[test]
fn every_message_that_fires_join_one_or_two_is_recorded() -> Result<()> {
    let f = Fixture::new()?;
    f.window(
        "20261021T100000Z-0000",
        &[(
            "slack",
            slack_post(
                "C0EXAMPLE02",
                "1793000200.000100",
                "2026-10-20T10:00:00Z",
                "Ana",
                "U0ANA",
                "An update.",
            ),
        )],
    )?;
    f.marker("20261021T100000Z-0000")?;
    f.record(
        "commitments/due-today.md",
        &commitment("open", "2026-10-30", "slack:C0EXAMPLE02/1793000200.000100"),
    )?;
    f.record(
        "questions/widgets.md",
        &format!("---\ntype: question\nstatus: open\nquestion: Is it done?\nsource: {ISSUE}\n---\nAsked.\n"),
    )?;
    let first = "slack:C0EXAMPLE02/1793372400.000100";
    let later = "slack:C0EXAMPLE02/1793376000.000100";
    f.window(
        "20261030T170000Z-0000",
        &[
            (
                "slack",
                slack_post(
                    "C0EXAMPLE02",
                    "1793372400.000100",
                    "2026-10-30T15:00:00Z",
                    "Ana",
                    "U0ANA",
                    "Today: example-org/widgets#7 is next.",
                ),
            ),
            (
                "slack",
                with(
                    slack_post(
                        "C0EXAMPLE02",
                        "1793376000.000100",
                        "2026-10-30T16:00:00Z",
                        "Ana",
                        "U0ANA",
                        "Done: example-org/widgets#7 is fixed.",
                    ),
                    &json!({ "thread": first }),
                ),
            ),
        ],
    )?;
    let (unit, _) = f.unit(first, &[])?;
    let found = |path: &str| -> Result<Vec<Value>> {
        let candidate = array(&unit, "candidates")?
            .iter()
            .find(|candidate| candidate.get("path") == Some(&json!(path)))
            .with_context(|| format!("{path} is no candidate: {unit}"))?;
        let mut found = candidate
            .get("found_by")
            .and_then(Value::as_array)
            .context("found_by")?
            .clone();
        found.sort_by_key(ToString::to_string);
        Ok(found)
    };
    assert_eq!(
        found("commitments/due-today.md")?,
        vec![
            json!({"join": "author", "message": first}),
            json!({"join": "author", "message": later})
        ],
        "{unit}"
    );
    assert_eq!(
        found("questions/widgets.md")?,
        vec![
            json!({"join": "reference", "message": first}),
            json!({"join": "reference", "message": later})
        ],
        "{unit}"
    );
    Ok(())
}

pub(super) const EVENT_28: &str = "gcal:primary/stand0series_20261028T173000Z";
pub(super) const EVENT_30: &str = "gcal:primary/stand0series_20261030T173000Z";
pub(super) const TRANSCRIPTS: &str = "shared-drive:0AEXAMPLETRANSCRIPTS";

pub(super) fn event(pointer: &str, start: &str, end: &str, title: &str) -> Value {
    with(
        message(
            pointer,
            "primary",
            start,
            "Ada",
            &format!("When: {start} to {end}\nAttendees: ada@example.com, grace@example.com"),
        ),
        &json!({
            "label": "primary",
            "title": title,
            "raw": { "start": { "dateTime": start }, "end": { "dateTime": end } }
        }),
    )
}

pub(super) fn notes(id: &str, stream: &str, at: &str, title: &str, text: &str) -> Value {
    with(
        message(&format!("drive:{id}"), stream, at, "Ada", text),
        &json!({ "label": "drive", "title": title }),
    )
}

/// Notes text as Gemini writes it: a byte-order mark, then a line no notes pattern matches.
const NOTES_TEXT: &str =
    "\u{feff}Rate these notes before you go\nWeekly sync notes: the release is on track.";

/// A recurring standup: the 28th's record holds three decisions with no outcome, the 27th's
/// rows all carry outcomes, the 25 September record is past 30 days, and the 30th has its own
/// record, which names its event. Its events are stored, the 30th's after the marker.
pub(super) fn standup(f: &Fixture) -> Result<()> {
    f.window(
        "20261028T180000Z-0000",
        &[
            (
                "calendar",
                event(
                    EVENT_28,
                    "2026-10-28T17:30:00Z",
                    "2026-10-28T17:45:00Z",
                    "Weekly sync ",
                ),
            ),
            (
                "calendar",
                event(
                    "gcal:primary/stand0series_20261027T173000Z",
                    "2026-10-27T17:30:00Z",
                    "2026-10-27T17:45:00Z",
                    "Weekly sync ",
                ),
            ),
        ],
    )?;
    f.marker("20261028T180000Z-0000")?;
    f.window(
        "20261030T170000Z-0000",
        &[(
            "calendar",
            event(
                EVENT_30,
                "2026-10-30T17:30:00Z",
                "2026-10-30T17:45:00Z",
                "Weekly sync ",
            ),
        )],
    )?;
    f.window(
        "20261031T170000Z-0000",
        &[(
            "calendar",
            event(
                "gcal:primary/stand0series_20261031T173000Z",
                "2026-10-31T17:30:00Z",
                "2026-10-31T17:45:00Z",
                "Weekly sync ",
            ),
        )],
    )?;
    f.record(
        "meetings/2026-10-28-weekly-sync.md",
        &format!("---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-10-28\ndate: 2026-10-28\nattendees: [ada, grace]\nattendees_source: {EVENT_28}\n---\n# Weekly sync\n\n## Decisions\n\n1. Ship the widget on Friday.\n2. Keep the old parser one more week.\n3. Ask the partner for the test logs.\n"),
    )?;
    f.record(
        "meetings/2026-10-27-weekly-sync.md",
        "---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-10-27\ndate: 2026-10-27\nattendees: [ada]\nsource: gcal:primary/stand0series_20261027T173000Z\n---\n# Weekly sync\n\n## Decisions\n\n1. Rename the gear module.\n   Outcome 2026-10-28: done (gcal:primary/stand0series_20261028T173000Z)\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Ada | Write the notes ; outcome 2026-10-28: written (gcal:primary/stand0series_20261028T173000Z) |\n",
    )?;
    f.record(
        "meetings/2026-09-25-weekly-sync.md",
        "---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-09-25\ndate: 2026-09-25\nattendees: [ada]\nsource: gcal:primary/stand0series_20260925T173000Z\n---\n# Weekly sync\n\n## Decisions\n\n1. Start the widget.\n",
    )?;
    f.record(
        "meetings/2026-10-30-weekly-sync.md",
        &format!("---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees: [ada, grace]\nevent: {EVENT_30}\n---\n# Weekly sync\n"),
    )?;
    f.file(
        "extract.toml",
        &format!("[meetings]\ntranscript_streams = [\"{TRANSCRIPTS}\"]\n"),
    )?;
    Ok(())
}

fn series_candidates(unit: &Value) -> Result<Vec<(String, String)>> {
    array(unit, "candidates")?
        .iter()
        .map(|candidate| {
            let path = candidate
                .get("path")
                .and_then(Value::as_str)
                .context("path")?;
            let found = candidate.pointer("/found_by/0").context("found_by")?;
            assert_eq!(found.get("join"), Some(&json!("series")), "{candidate}");
            assert_eq!(found.get("event"), Some(&json!(EVENT_30)), "{candidate}");
            let meeting = found
                .get("meeting")
                .and_then(Value::as_str)
                .context("meeting")?;
            Ok((path.to_owned(), meeting.to_owned()))
        })
        .collect()
}

fn own_and_earlier() -> Vec<(String, String)> {
    vec![
        (
            "meetings/2026-10-30-weekly-sync.md".to_owned(),
            "own".to_owned(),
        ),
        (
            "meetings/2026-10-28-weekly-sync.md".to_owned(),
            "earlier".to_owned(),
        ),
    ]
}

/// Join 3 on notes whose title and text are only alike once read as stored: Gemini notes
/// through stream `drive`, whose `title` field holds a doubled space and whose `text` starts
/// with a byte-order mark and another line, match the stored event whose `title` field ends in a
/// space and that starts two minutes later. The candidates are that event's own record and the
/// 28th's, which holds open rows; not the 27th's, whose rows all carry outcomes, nor the one
/// older than 30 days. The same notes through `meet` and through a shared drive match too.
#[test]
fn join_three_matches_gemini_notes_by_their_stored_title_from_any_drive_stream() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let title = "Weekly sync  - 2026/10/30 10:28 PDT - Notes by Gemini";
    let streams = ["drive", "meet", "shared-drive:0AEXAMPLEDRIVE"];
    let mut stored = Vec::new();
    for (n, stream) in streams.iter().enumerate() {
        stored.push((
            "drive",
            notes(
                &format!("1notes{n}00000000000000000000"),
                stream,
                "2026-10-30T18:05:00Z",
                title,
                NOTES_TEXT,
            ),
        ));
    }
    f.window("20261030T190000Z-0000", &stored)?;
    for (n, stream) in streams.iter().enumerate() {
        let (unit, _) = f.unit(&format!("drive:1notes{n}00000000000000000000"), &[])?;
        assert_eq!(
            series_candidates(&unit)?,
            own_and_earlier(),
            "{stream}: {unit}"
        );
    }
    let (unit, _) = f.unit(&format!("drive:1notes{}00000000000000000000", 0), &[])?;
    let rows = array(
        array(&unit, "candidates")?
            .get(1)
            .context("the 28th's record")?,
        "rows",
    )?;
    assert_eq!(
        rows,
        &vec![
            json!({ "id": "d1", "text": "Ship the widget on Friday.", "open": true }),
            json!({ "id": "d2", "text": "Keep the old parser one more week.", "open": true }),
            json!({ "id": "d3", "text": "Ask the partner for the test logs.", "open": true }),
        ]
    );
    Ok(())
}

/// A notes pattern in the first line of the text, under a title that is not one, matches no
/// event: only the stored `title` field is read.
#[test]
fn join_three_reads_the_title_field_not_the_text() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261030T190000Z-0000",
        &[(
            "drive",
            notes(
                "1untitled0000000000000000000",
                "drive",
                "2026-10-30T18:05:00Z",
                "Untitled document",
                "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini\nThe release is on track.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1untitled0000000000000000000"), &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    Ok(())
}

/// A transcript (a message of a stream `extract.toml` names) whose text names no audio file
/// matches the event whose span holds its stored time, and a Calendar event message is its own
/// event: its own record cites it, so only the earlier series record is a candidate.
#[test]
fn join_three_fires_for_a_transcript_on_its_time_and_for_a_calendar_event() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261030T190000Z-0000",
        &[(
            "drive",
            notes(
                "1transcript00000000000000000",
                TRANSCRIPTS,
                "2026-10-30T17:35:00Z",
                "Standup transcript",
                "Ada: the release is on track.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1transcript00000000000000000"), &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    let (unit, _) = f.unit(EVENT_30, &[])?;
    assert_eq!(
        paths(&unit, "records")?,
        vec!["meetings/2026-10-30-weekly-sync.md".to_owned()]
    );
    assert_eq!(
        series_candidates(&unit)?,
        vec![(
            "meetings/2026-10-28-weekly-sync.md".to_owned(),
            "earlier".to_owned()
        )],
        "{unit}"
    );
    Ok(())
}

/// A transcript's file is written when its recording ends, which can be hours after its event
/// ends, so its stored time finds no event. Its text names the audio it was made from,
/// `audio-<UTC yyyymmddHHMMSS>.mp3`, the recording's start, and that start finds the event: one
/// named two minutes before the 30th's start, stored 3h17m after the event ended; one named 9m48s
/// after the start, stored 1h49m after it ended; and one that names two audio files, of which the
/// first is read. Control: matched on their stored times, none finds an event.
#[test]
fn join_three_matches_a_transcript_on_the_start_its_text_names() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let transcripts = [
        (
            "1named0before000000000000000",
            "2026-10-30T21:02:00Z",
            "Recording audio-20261030172800.mp3\nAda: the release is on track.",
        ),
        (
            "1named0after0000000000000000",
            "2026-10-30T19:34:00Z",
            "Recording audio-20261030173948.mp3\nAda: the release is on track.",
        ),
        (
            "1named0twice0000000000000000",
            "2026-10-30T21:02:00Z",
            "Recording audio-20261030172800.mp3, then audio-20261031172800.mp3\nAda: on track.",
        ),
    ];
    let stored: Vec<(&str, Value)> = transcripts
        .iter()
        .map(|(id, at, text)| ("drive", notes(id, TRANSCRIPTS, at, "Transcript", text)))
        .collect();
    f.window("20261030T220000Z-0000", &stored)?;
    for (id, ..) in transcripts {
        let (unit, _) = f.unit(&format!("drive:{id}"), &[])?;
        assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{id}: {unit}");
    }
    Ok(())
}

/// A name that does not read as a UTC time is no name: the transcript matches on its stored
/// time, which is inside the 30th's event.
#[test]
fn a_transcript_name_that_is_no_utc_time_counts_as_none() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261030T190000Z-0000",
        &[(
            "drive",
            notes(
                "1badname00000000000000000000",
                TRANSCRIPTS,
                "2026-10-30T17:35:00Z",
                "Transcript",
                "Recording audio-20261399999999.mp3\nAda: the release is on track.",
            ),
        )],
    )?;
    let (unit, _) = f.unit("drive:1badname00000000000000000000", &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    Ok(())
}

/// A transcript that names no start and is stored 30 minutes after an hour-long event ended,
/// 90 minutes after it started, matches no event: join 3 does not match by how long ago an event
/// ended. The same transcript in a stream `extract.toml` does not name fires no join even when
/// its time is inside an event.
#[test]
fn a_transcript_matches_no_ended_event_and_no_stream_outside_the_list() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let planning = "gcal:primary/plan0series_20261030T140000Z";
    f.window(
        "20261030T150000Z-0000",
        &[(
            "calendar",
            event(
                planning,
                "2026-10-30T14:00:00Z",
                "2026-10-30T15:00:00Z",
                "Planning",
            ),
        )],
    )?;
    f.record(
        "meetings/2026-10-30-planning.md",
        &format!("---\ntype: meeting\nstatus: scheduled\ntitle: Planning 2026-10-30\ndate: 2026-10-30\nattendees: [ada]\nevent: {planning}\n---\n# Planning\n"),
    )?;
    f.window(
        "20261030T190000Z-0000",
        &[
            (
                "drive",
                notes(
                    "1ended3000000000000000000000",
                    TRANSCRIPTS,
                    "2026-10-30T15:30:00Z",
                    "Transcript",
                    "Ada: the plan holds.",
                ),
            ),
            (
                "drive",
                notes(
                    "1unlisted0000000000000000000",
                    "shared-drive:0AEXAMPLEOTHER",
                    "2026-10-30T17:35:00Z",
                    "Transcript",
                    "Ada: the release is on track.",
                ),
            ),
        ],
    )?;
    for id in [
        "1ended3000000000000000000000",
        "1unlisted0000000000000000000",
    ] {
        let (unit, _) = f.unit(&format!("drive:{id}"), &[])?;
        assert_eq!(
            array(&unit, "candidates")?,
            &Vec::<Value>::new(),
            "{id}: {unit}"
        );
    }
    Ok(())
}

/// Each zone of `NOTES_ZONES` reads its fixed offset, and a `GMT` or `UTC` zone the offset it
/// writes: notes stamped 17:28 UTC in that zone's local time match the 30th's event. `IST` names
/// three zones, so notes stamped in it match no event and the unit read says so. Control: a
/// table that guessed an offset for `IST` matches.
#[test]
fn each_gemini_zone_reads_its_offset_and_ist_matches_no_event() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let zones = [
        ("UTC", "17:28"),
        ("GMT", "17:28"),
        ("BST", "18:28"),
        ("CET", "18:28"),
        ("CEST", "19:28"),
        ("EST", "12:28"),
        ("EDT", "13:28"),
        ("CST", "11:28"),
        ("CDT", "12:28"),
        ("MST", "10:28"),
        ("MDT", "11:28"),
        ("PST", "09:28"),
        ("PDT", "10:28"),
        ("GMT-07:00", "10:28"),
        ("UTC+5", "22:28"),
        ("IST", "22:58"),
    ];
    let id = |at: usize| format!("1zone{at:02}00000000000000000000");
    let mut stored = Vec::new();
    for (at, (zone, local)) in zones.iter().enumerate() {
        stored.push((
            "drive",
            notes(
                &id(at),
                "drive",
                "2026-10-30T18:05:00Z",
                &format!("Weekly sync - 2026/10/30 {local} {zone} - Notes by Gemini"),
                NOTES_TEXT,
            ),
        ));
    }
    f.window("20261030T190000Z-0000", &stored)?;
    for (at, (zone, _)) in zones.iter().enumerate() {
        let key = format!("drive:{}", id(at));
        let (unit, stderr) = f.unit(&key, &[])?;
        if *zone == "IST" {
            assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
            assert_eq!(
                unit.get("zone_misses"),
                Some(&json!([{ "message": key, "zone": "IST", "miss": "not_in_table" }]))
            );
            assert!(
                stderr.contains(&format!("{key} join 3: zone IST not in NOTES_ZONES")),
                "{stderr}"
            );
        } else {
            assert_eq!(
                series_candidates(&unit)?,
                own_and_earlier(),
                "{zone}: {unit}"
            );
        }
    }
    Ok(())
}

/// Notes in `CST`, which the table reads as US Central time, whose only stored event of that
/// title starts at the China Standard Time reading, match no event: the unit lists the miss and
/// prints `ctx thread: <message> join 3: no event for zone CST`. Notes that match their event
/// print neither join 3 line. Control: a build that prints no line for a table zone that matched
/// nothing fails.
#[test]
fn notes_in_a_table_zone_with_no_event_print_their_line() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261031T030000Z-0000",
        &[
            (
                "drive",
                notes(
                    "1chinacst0000000000000000000",
                    "drive",
                    "2026-10-31T02:00:00Z",
                    "Weekly sync - 2026/10/31 01:28 CST - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
            (
                "drive",
                notes(
                    "1matched00000000000000000000",
                    "drive",
                    "2026-10-30T18:05:00Z",
                    "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
        ],
    )?;
    let key = "drive:1chinacst0000000000000000000";
    let (unit, stderr) = f.unit(key, &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    assert_eq!(
        unit.get("zone_misses"),
        Some(&json!([{ "message": key, "zone": "CST", "miss": "no_event" }])),
        "{unit}"
    );
    assert!(
        stderr.contains(&format!("ctx thread: {key} join 3: no event for zone CST")),
        "{stderr}"
    );
    let (unit, stderr) = f.unit("drive:1matched00000000000000000000", &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    assert_eq!(unit.get("zone_misses"), Some(&json!([])), "{unit}");
    assert!(!stderr.contains("join 3:"), "{stderr}");
    Ok(())
}

/// The notes match their event within 60 minutes of its start, and no event further off: notes
/// stamped 59 minutes before the 30th's start match it, 61 minutes before match none, and the
/// 31st's instance of the series is never theirs.
#[test]
fn gemini_notes_match_their_event_within_sixty_minutes_and_no_other() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.record(
        "meetings/2026-10-31-weekly-sync.md",
        "---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-31\ndate: 2026-10-31\nattendees: [ada]\nevent: gcal:primary/stand0series_20261031T173000Z\n---\n# Weekly sync\n",
    )?;
    f.window(
        "20261030T190000Z-0000",
        &[
            (
                "drive",
                notes(
                    "1early590000000000000000000",
                    "drive",
                    "2026-10-30T18:05:00Z",
                    "Weekly sync - 2026/10/30 09:31 PDT - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
            (
                "drive",
                notes(
                    "1early610000000000000000000",
                    "drive",
                    "2026-10-30T18:05:00Z",
                    "Weekly sync - 2026/10/30 09:29 PDT - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
        ],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1early590000000000000000000"), &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    let (unit, _) = f.unit(&format!("drive:{}", "1early610000000000000000000"), &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    Ok(())
}

/// Notes join an event by the same test as a transcript (`thread::at_event`): inside its span,
/// or within 60 minutes of its start. Notes timed 90 minutes into a three-hour planning day
/// join it, though its start is 90 minutes off; notes timed 90 minutes after a one-hour sync's
/// end join nothing, and the unit lists the miss. Control: a match on the start alone (60
/// minutes either side) finds no event for the first.
#[test]
fn gemini_notes_join_an_event_whose_span_holds_their_time() -> Result<()> {
    let f = Fixture::new()?;
    let long = "gcal:primary/plan0series_20261105T150000Z";
    let short = "gcal:primary/quick0series_20261106T150000Z";
    f.window(
        "20261105T120000Z-0000",
        &[
            (
                "calendar",
                event(
                    long,
                    "2026-11-05T15:00:00Z",
                    "2026-11-05T18:00:00Z",
                    "Planning day",
                ),
            ),
            (
                "calendar",
                event(
                    short,
                    "2026-11-06T15:00:00Z",
                    "2026-11-06T16:00:00Z",
                    "Quick sync",
                ),
            ),
        ],
    )?;
    f.marker("20261105T120000Z-0000")?;
    for (path, date, title, pointer) in [
        (
            "meetings/2026-11-05-planning-day.md",
            "2026-11-05",
            "Planning day",
            long,
        ),
        (
            "meetings/2026-11-06-quick-sync.md",
            "2026-11-06",
            "Quick sync",
            short,
        ),
    ] {
        f.record(
            path,
            &format!("---\ntype: meeting\nstatus: scheduled\ntitle: {title} {date}\ndate: {date}\nattendees: [ada]\nevent: {pointer}\n---\n# {title}\n"),
        )?;
    }
    f.window(
        "20261106T190000Z-0000",
        &[
            (
                "drive",
                notes(
                    "1inspan00000000000000000000",
                    "drive",
                    "2026-11-05T18:20:00Z",
                    "Planning day - 2026/11/05 16:30 UTC - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
            (
                "drive",
                notes(
                    "1pastend00000000000000000000",
                    "drive",
                    "2026-11-06T17:40:00Z",
                    "Quick sync - 2026/11/06 17:30 UTC - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
        ],
    )?;
    let (unit, _) = f.unit("drive:1inspan00000000000000000000", &[])?;
    let candidates: Vec<(Option<&Value>, Option<&Value>)> = array(&unit, "candidates")?
        .iter()
        .map(|candidate| (candidate.get("path"), candidate.pointer("/found_by/0/join")))
        .collect();
    assert_eq!(
        candidates,
        vec![(
            Some(&json!("meetings/2026-11-05-planning-day.md")),
            Some(&json!("series"))
        )],
        "{unit}"
    );
    let key = "drive:1pastend00000000000000000000";
    let (unit, _) = f.unit(key, &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    assert_eq!(
        unit.get("zone_misses"),
        Some(&json!([{ "message": key, "zone": "UTC", "miss": "no_event" }])),
        "{unit}"
    );
    Ok(())
}

/// The unit names the event of a transcript or of notes only when one event fits, since a new meeting
/// record takes it: a second event at the same time leaves a transcript none, and one of the same
/// title leaves the notes none too. The series is still found by the nearest. Control: the same event
/// held in a second calendar is one event.
#[test]
fn the_unit_names_an_event_only_when_one_fits() -> Result<()> {
    const TRANSCRIPT: &str = "1transcript00000000000000000";
    const NOTES: &str = "1notes0000000000000000000000";
    for (second, transcript, titled) in [
        (None, true, true),
        (
            Some((
                "gcal:primary/design0review_20261030T171500Z",
                "Design review",
            )),
            false,
            true,
        ),
        (
            Some(("gcal:primary/other0sync00_20261030T171500Z", "Weekly sync")),
            false,
            false,
        ),
        (
            Some(("gcal:team/stand0series_20261030T173000Z", "Weekly sync")),
            true,
            true,
        ),
    ] {
        let f = Fixture::new()?;
        standup(&f)?;
        if let Some((pointer, title)) = second {
            let start = if pointer.ends_with("T171500Z") {
                "2026-10-30T17:15:00Z"
            } else {
                "2026-10-30T17:30:00Z"
            };
            f.window(
                "20261030T171000Z-0000",
                &[(
                    "calendar",
                    event(pointer, start, "2026-10-30T18:00:00Z", title),
                )],
            )?;
        }
        let at = "2026-10-30T17:35:00Z";
        let title = "Weekly sync - 2026/10/30 10:30 PDT - Notes by Gemini";
        f.window(
            "20261030T190000Z-0000",
            &[
                (
                    "drive",
                    notes(TRANSCRIPT, TRANSCRIPTS, at, "Transcript", "Ada: on track."),
                ),
                ("drive", notes(NOTES, "drive", at, title, NOTES_TEXT)),
            ],
        )?;
        for (id, named) in [(TRANSCRIPT, transcript), (NOTES, titled)] {
            let key = format!("drive:{id}");
            let (unit, _) = f.unit(&key, &[])?;
            let event = unit
                .get("events")
                .and_then(|events| events.get(&key))
                .and_then(|matched| matched.get("event"))
                .and_then(Value::as_str);
            assert_eq!(event.is_some(), named, "{second:?} {id}: {unit}");
            assert!(
                event.is_none_or(|event| event.ends_with("/stand0series_20261030T173000Z")),
                "{second:?} {id}: {event:?}"
            );
            assert_eq!(
                series_candidates(&unit)?,
                own_and_earlier(),
                "{second:?} {id}: {unit}"
            );
        }
    }
    Ok(())
}
