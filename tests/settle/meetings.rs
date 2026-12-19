//! The meeting rule: a meeting dated before the day of the ingest marker's window end, none of
//! whose cited threads holds stored notes or a transcript, becomes `unconfirmed`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use super::{
    another_writer, argv_of, asks, commitment, fixture, meeting, meeting_fixture, meeting_store,
    ran, settle_with_meetings, today, Before, Extras, Proxy, ALL, EXTRACT, NOTES_TITLE,
    UNCONFIRMED_LINE,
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

/// `ctx thread --record` names the title of each stored message of each thread the record cites,
/// which the meeting rule reads its notes by.
#[test]
fn the_thread_answer_names_each_stored_title() -> Result<()> {
    let path = "meetings/with-notes.md";
    let fixture = meeting_fixture(
        "settle-thread-titles",
        &[(path, meeting("open", Some("2026-11-18"), "echo:NOTES/1"))],
        Some(EXTRACT),
    )?;
    let answer = fixture.client(&fixture.origin, &["--json", "thread", "--record", path])?;

    assert_eq!(answer.exit_code, 0, "{}", ran(&answer));
    let threads: Value = serde_json::from_str(&answer.stdout)?;
    let thread = threads
        .pointer("/data/threads/0")
        .context("the answer names no thread")?;
    assert_eq!(thread.get("thread_key"), Some(&json!("echo:NOTES/1")));
    assert_eq!(
        thread.get("titles"),
        Some(&json!([NOTES_TITLE])),
        "{thread}"
    );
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
