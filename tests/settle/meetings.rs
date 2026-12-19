//! The meeting rule: a meeting dated before the day of the ingest marker's window end, none of
//! whose cited threads holds stored notes or a transcript, becomes `unconfirmed`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use super::{
    another_writer, argv_of, asks, calendar_event, commitment, fixture, meeting, meeting_fixture,
    meeting_store, ran, settle_with_meetings, today, Before, Extras, Proxy, ALL, EXTRACT,
    EXTRACT_PACIFIC, NOTES_TITLE, UNCONFIRMED_LINE,
};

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

/// `ctx thread --record` names each stored message with a title of each thread the record
/// cites, with its pointer, time, stream and title, and the recording start its text names as
/// `audio-<yyyymmddHHMMSS>.mp3`, which the meeting rule reads a meeting's own notes and
/// transcripts by.
#[test]
fn the_thread_answer_names_each_titled_message() -> Result<()> {
    let path = "meetings/with-notes.md";
    let fixture = meeting_fixture(
        "settle-thread-titled",
        &[(
            path,
            meeting(
                "open",
                Some("2026-11-18"),
                "echo:NOTES/1 and echo:TRANSCRIPT/2",
            ),
        )],
        Some(EXTRACT),
    )?;
    let answer = fixture.client(&fixture.origin, &["--json", "thread", "--record", path])?;

    assert_eq!(answer.exit_code, 0, "{}", ran(&answer));
    let threads: Value = serde_json::from_str(&answer.stdout)?;
    let titled = |key: &str| {
        threads
            .pointer("/data/threads")
            .and_then(Value::as_array)
            .and_then(|threads| {
                threads
                    .iter()
                    .find(|thread| thread.get("thread_key") == Some(&json!(key)))
            })
            .and_then(|thread| thread.get("titled"))
            .cloned()
    };
    assert_eq!(
        titled("echo:NOTES/1"),
        Some(
            json!([{"pointer": "echo:NOTES/1", "ts": "2026-11-18T18:30:00Z",
                     "stream": "C0EXAMPLE01", "title": NOTES_TITLE}])
        ),
        "{threads}"
    );
    assert_eq!(
        titled("echo:TRANSCRIPT/2"),
        Some(
            json!([{"pointer": "echo:TRANSCRIPT/2", "ts": "2026-11-18T18:30:00Z",
                     "stream": "transcripts-example", "title": "Planning call transcript",
                     "recording_start": "2026-11-17T17:00:00Z"}])
        ),
        "{threads}"
    );
    Ok(())
}

/// Notes are a meeting's own only on the day their title gives: an earlier meeting citing a later
/// meeting's notes, as when that meeting's row outcomes are written onto it, becomes
/// `unconfirmed`. Control: the meeting on the notes' day is left.
#[test]
fn a_past_meeting_citing_a_later_meetings_notes_becomes_unconfirmed() -> Result<()> {
    let fixture = meeting_fixture(
        "settle-meeting-later-notes",
        &[
            (
                "meetings/earlier.md",
                meeting("open", Some("2026-11-11"), "echo:NOTES/1"),
            ),
            (
                "meetings/on-the-day.md",
                meeting("open", Some("2026-11-18"), "echo:NOTES/1"),
            ),
        ],
        Some(EXTRACT),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        fixture.status("meetings/earlier.md")?,
        "unconfirmed",
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.status("meetings/on-the-day.md")?, "open");
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 1 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// With no Calendar event among its cited threads, a meeting's own transcript is one recorded on
/// its date in the tree's zone, UTC when `extract.toml` sets none: the day of the time its text
/// names as `audio-<yyyymmddHHMMSS>.mp3`, or else of the message's time. A transcript stored on
/// 2026-11-18 whose text names a recording of 2026-11-17 is the 2026-11-17 meeting's, and not the
/// 2026-11-18 meeting's; control: one that names no recording is not the 2026-11-17 meeting's.
#[test]
fn a_transcript_is_a_meetings_own_on_the_day_of_its_recording() -> Result<()> {
    let fixture = meeting_fixture(
        "settle-meeting-recording-day",
        &[
            (
                "meetings/recorded.md",
                meeting("open", Some("2026-11-17"), "echo:TRANSCRIPT/2"),
            ),
            (
                "meetings/day-stored.md",
                meeting("open", Some("2026-11-18"), "echo:TRANSCRIPT/2"),
            ),
            (
                "meetings/no-recording-named.md",
                meeting("open", Some("2026-11-17"), "echo:TRANSCRIPT/1"),
            ),
        ],
        Some(EXTRACT),
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        fixture.status("meetings/recorded.md")?,
        "open",
        "{}",
        ran(&run)
    );
    for path in ["meetings/day-stored.md", "meetings/no-recording-named.md"] {
        assert_eq!(
            fixture.status(path)?,
            "unconfirmed",
            "{path}: {}",
            ran(&run)
        );
    }
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 2 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// With a Calendar event among its cited threads, a meeting's own notes and transcripts are those
/// made at that event: the notes title's time, read in its zone, or the transcript's recording
/// start within the event's span, or within an hour of its start. The evening call of 2026-11-17
/// in the Pacific zone, an event from 00:30 to 01:30 UTC on 2026-11-18, counts the transcript
/// recorded at 00:32 UTC and the one recorded at 00:00 UTC, 30 minutes before, and the notes
/// titled 16:40 PST, though their UTC day is not the meeting's date and the tree sets no zone.
/// Controls: a transcript recorded 90 minutes before, one recorded hours before on the meeting's
/// UTC date, and notes titled 10:00 PST on the meeting's own date, hours before the event, are
/// not its own.
#[test]
fn a_meetings_own_notes_and_transcripts_are_those_at_its_event() -> Result<()> {
    let event = "gcal:primary/EVENT-EVENING";
    let cases = [
        ("meetings/recorded-inside.md", "echo:TRANSCRIPT/3", "open"),
        (
            "meetings/recorded-30-before.md",
            "echo:TRANSCRIPT/4",
            "open",
        ),
        ("meetings/notes-inside.md", "echo:NOTES/3", "open"),
        (
            "meetings/recorded-90-before.md",
            "echo:TRANSCRIPT/5",
            "unconfirmed",
        ),
        (
            "meetings/recorded-hours-before.md",
            "echo:TRANSCRIPT/2",
            "unconfirmed",
        ),
        (
            "meetings/notes-hours-before.md",
            "echo:NOTES/4",
            "unconfirmed",
        ),
    ];
    let meetings: Vec<(&str, String)> = cases
        .iter()
        .map(|(path, cites, _)| {
            (
                *path,
                meeting("open", Some("2026-11-17"), &format!("{event} and {cites}")),
            )
        })
        .collect();
    let fixture = fixture(
        "settle-meeting-event",
        Some(&settle_with_meetings()),
        &meetings,
        &[],
        &Extras {
            extract: Some(EXTRACT),
            stored: meeting_store(),
            calendar: vec![calendar_event(
                "EVENT-EVENING",
                "Evening review",
                "2026-11-18T00:30:00Z",
                "2026-11-18T01:30:00Z",
            )],
            marker: true,
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    for (path, _, status) in cases {
        assert_eq!(fixture.status(path)?, status, "{path}: {}", ran(&run));
    }
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 3 unconfirmed, 3 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    let answer = fixture.client(
        &fixture.origin,
        &[
            "--json",
            "thread",
            "--record",
            "meetings/recorded-inside.md",
        ],
    )?;
    let threads: Value = serde_json::from_str(&answer.stdout).with_context(|| ran(&answer))?;
    let titled = threads
        .pointer("/data/threads")
        .and_then(Value::as_array)
        .and_then(|threads| {
            threads
                .iter()
                .find(|thread| thread.get("thread_key") == Some(&json!(event)))
        })
        .and_then(|thread| thread.get("titled"))
        .cloned();
    assert_eq!(
        titled,
        Some(
            json!([{"pointer": event, "ts": "2026-11-18T00:30:00Z", "stream": "primary",
                     "title": "Evening review", "event_end": "2026-11-18T01:30:00Z"}])
        ),
        "{threads}"
    );
    Ok(())
}

/// With no Calendar event, a transcript is a meeting's own when its recording start falls on the
/// meeting's date in the zone `[meetings] zone` names, or in UTC: the evening call of 2026-11-17,
/// recorded at 00:32 UTC on 2026-11-18, is the 2026-11-17 meeting's in `America/Los_Angeles`.
/// Control: with the zone unset, UTC alone, it is not.
#[test]
fn with_no_event_a_transcripts_day_is_read_in_the_trees_zone() -> Result<()> {
    let path = "meetings/evening.md";
    for (label, extract, status) in [
        ("settle-meeting-pacific", EXTRACT_PACIFIC, "open"),
        ("settle-meeting-utc", EXTRACT, "unconfirmed"),
    ] {
        let fixture = meeting_fixture(
            label,
            &[(
                path,
                meeting("open", Some("2026-11-17"), "echo:TRANSCRIPT/3"),
            )],
            Some(extract),
        )?;
        let run = fixture.settle(&ALL)?;

        assert_eq!(run.exit_code, 0, "{label}: {}", ran(&run));
        assert_eq!(fixture.status(path)?, status, "{label}: {}", ran(&run));
    }
    Ok(())
}

/// With no Calendar event, notes are a meeting's own when its date is the day their title gives
/// or that time's UTC day: notes titled 17:55 PST on 2026-11-18, 01:55 UTC on 2026-11-19, count
/// for a meeting dated either day. Control: a meeting dated 2026-11-17, neither, is marked.
#[test]
fn with_no_event_notes_count_on_their_written_or_utc_day() -> Result<()> {
    let cases = [
        ("meetings/written-day.md", "2026-11-18", "open"),
        ("meetings/utc-day.md", "2026-11-19", "open"),
        ("meetings/neither-day.md", "2026-11-17", "unconfirmed"),
    ];
    let meetings: Vec<(&str, String)> = cases
        .iter()
        .map(|(path, date, _)| (*path, meeting("open", Some(date), "echo:NOTES/5")))
        .collect();
    let fixture = meeting_fixture("settle-meeting-notes-days", &meetings, Some(EXTRACT))?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    for (path, _, status) in cases {
        assert_eq!(fixture.status(path)?, status, "{path}: {}", ran(&run));
    }
    Ok(())
}

/// A past meeting that cites a message of a stream the tree's transcript list names stays as it
/// is and counts as left.
#[test]
fn a_past_meeting_citing_a_transcript_stays_and_counts_as_left() -> Result<()> {
    let path = "meetings/with-transcript.md";
    let fixture = meeting_fixture(
        "settle-meeting-transcript",
        &[(
            path,
            meeting("open", Some("2026-11-18"), "echo:TRANSCRIPT/1"),
        )],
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

/// The meeting rule needs the tree's transcript list: with no `extract.toml`, or one whose list
/// names no stream, the pass stops, naming the file, and marks nothing, where it would otherwise
/// read a transcript as no notes and mark its meeting.
#[test]
fn the_meeting_rule_without_a_transcript_list_stops_the_pass() -> Result<()> {
    let path = "meetings/with-transcript.md";
    for (label, extract) in [
        ("settle-meeting-no-list", None),
        (
            "settle-meeting-empty-list",
            Some("[meetings]\ntranscript_streams = []\n"),
        ),
    ] {
        let fixture = meeting_fixture(
            label,
            &[(
                path,
                meeting("open", Some("2026-11-18"), "echo:TRANSCRIPT/1"),
            )],
            extract,
        )?;
        let main_before = fixture.main()?;
        let run = fixture.settle(&ALL)?;

        assert_ne!(run.exit_code, 0, "{label}: {}", ran(&run));
        assert!(
            run.stderr.contains("extract.toml"),
            "{label}: {}",
            ran(&run)
        );
        assert!(
            run.stderr.contains("transcript_streams"),
            "{label}: {}",
            ran(&run)
        );
        assert_eq!(fixture.status(path)?, "open", "{label}");
        assert_eq!(fixture.main()?, main_before, "{label}");
    }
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

/// A meeting another writer changed after the pass listed it, here by citing its stored notes, is
/// not marked on the listing's reading of it: the pass counts it unreadable, and the next pass
/// reads it again.
#[test]
fn a_meeting_changed_after_the_listing_is_not_marked() -> Result<()> {
    let path = "meetings/no-notes.md";
    let fixture = meeting_fixture(
        "settle-meeting-changed",
        &[(path, meeting("open", Some("2026-11-18"), "echo:INVITE/1"))],
        Some(EXTRACT),
    )?;
    let target = fixture.server.local_address()?;
    let changed = Arc::new(Mutex::new(false));
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .no_proxy()
        .build()?;
    let before: Before = Box::new(move |request| {
        if request.path != "/v1/command" || !asks(&argv_of(request)?, &["record", "show", path]) {
            return Ok(());
        }
        let mut once = changed.lock().map_err(|_| anyhow!("poisoned"))?;
        if *once {
            return Ok(());
        }
        *once = true;
        another_writer(&http, target, path, "Its notes: echo:NOTES/1.")
    });
    let proxy = Proxy::start(target, before, Box::new(|_, answer| Ok(answer)))?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let (text, frontmatter) = fixture.show(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(text.contains("Its notes: echo:NOTES/1."), "{text}");
    assert_eq!(
        frontmatter.get("status"),
        Some(&json!("open")),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout.contains(&format!(
            "settle: unreadable {path}: it changed after the pass listed it; the next pass \
             reads it again\n"
        )),
        "{}",
        ran(&run)
    );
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
        &[("ACME-1", "merged")],
        &Extras {
            extract: Some("[meetings\ntranscript_streams = [\"transcripts-example\"]\n"),
            stored: meeting_store(),
            marker: true,
            ..Extras::default()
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

/// Over two runs of the meetings above, no run reads `ctx open --overdue`, which reads
/// `revisit_by`, not a meeting's date, and a meeting the first run marked is not listed again.
#[test]
fn no_run_reads_overdue_and_a_marked_meeting_is_not_listed_again() -> Result<()> {
    let meetings = [
        (
            "meetings/no-notes.md",
            meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
        ),
        (
            "meetings/with-notes.md",
            meeting("open", Some("2026-11-18"), "echo:NOTES/1"),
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
    let fixture = meeting_fixture("settle-meeting-twice", &meetings, Some(EXTRACT))?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let first = fixture.settle_through(&proxy.origin, &ALL)?;
    let second = fixture.settle_through(&proxy.origin, &ALL)?;
    let commands = proxy.commands()?;

    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    assert!(
        first
            .stdout
            .ends_with("settle: 0 closed, 1 unconfirmed, 1 left, 1 unreadable\n"),
        "{}",
        ran(&first)
    );
    assert!(
        second
            .stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 1 unreadable\n"),
        "{}",
        ran(&second)
    );
    assert_eq!(fixture.status("meetings/held.md")?, "held");
    assert!(
        !commands
            .iter()
            .any(|argv| argv.iter().any(|word| word == "--overdue")),
        "{commands:?}"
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

/// With no ingest marker, the meeting rule has no day to read dates against, so it reads no
/// meeting: one line says why for the whole pass, and every meeting stays as it is.
#[test]
fn with_no_marker_the_meeting_rule_reads_no_meeting() -> Result<()> {
    let path = "meetings/no-notes.md";
    let fixture = fixture(
        "settle-meeting-no-marker",
        Some(&settle_with_meetings()),
        &[(path, meeting("open", Some("2026-11-18"), "echo:INVITE/1"))],
        &[],
        &Extras {
            extract: Some(EXTRACT),
            stored: meeting_store(),
            marker: false,
            ..Extras::default()
        },
    )?;
    let before = fixture.text(path)?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text(path)?, before);
    assert!(
        run.stdout.contains(
            "settle: the meeting rule read no meeting: there is no ingest marker to read their \
             dates against\n"
        ),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}
