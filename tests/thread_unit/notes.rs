//! A meeting record's `notes_stored`: whether the store holds its own notes or transcript among
//! the threads it cites (design 2.9), by `ctx settle`'s test. With a Calendar event, notes count
//! when their title's time, read in its zone, and a transcript when its start, matches the event:
//! inside its span or within 60 minutes of its start. With no event, notes count when the
//! record's date is the title's day as written or its UTC day, and a transcript when it is its
//! start's day in `[meetings] zone` or in UTC. Notes in a zone that cannot be read keep the
//! written day only.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::joins::{event, notes, standup, EVENT_30, TRANSCRIPTS};
use super::{array, Fixture};

/// The `notes_stored` the unit of `key` gives the record at `path`.
fn notes_stored(f: &Fixture, key: &str, path: &str) -> Result<Value> {
    let (unit, _) = f.unit(key, &[])?;
    let record = array(&unit, "records")?
        .iter()
        .find(|record| record.get("path") == Some(&json!(path)))
        .with_context(|| format!("{path} is no record of {key}: {unit}"))?;
    Ok(record.get("notes_stored").cloned().unwrap_or(Value::Null))
}

/// A meeting record dated `date` that cites `source`, and names `event` when given.
fn meeting(date: &str, source: &str, event: Option<&str>) -> String {
    let event = event
        .map(|event| format!("event: {event}\n"))
        .unwrap_or_default();
    format!("---\ntype: meeting\nstatus: scheduled\ntitle: Sync {date}\ndate: {date}\n{event}source: {source}\n---\n# Sync\n")
}

/// Gemini notes `id` through stream `drive`, titled `title`.
fn gemini(id: &str, title: &str) -> (&'static str, Value) {
    (
        "drive",
        notes(
            id,
            "drive",
            "2026-11-07T08:00:00Z",
            title,
            "\u{feff}Rate these notes before you go\nThe release is on track.",
        ),
    )
}

/// Notes titled in `IST`, a zone that cannot be read, keep the day written in their title: they
/// are the 30th's record's own and not the 29th's. Control: a build that counts only notes whose
/// zone it reads finds none of the 30th's and fails.
#[test]
fn notes_titled_in_a_zone_that_cannot_be_read_keep_their_written_day() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let id = "1istnotes0000000000000000000";
    let key = format!("drive:{id}");
    f.window(
        "20261030T190000Z-0000",
        &[gemini(
            id,
            "India sync - 2026/10/30 10:28 IST - Notes by Gemini",
        )],
    )?;
    f.record(
        "meetings/2026-10-30-india-sync.md",
        &meeting("2026-10-30", &key, None),
    )?;
    f.record(
        "meetings/2026-10-29-india-sync.md",
        &meeting("2026-10-29", &key, None),
    )?;
    assert_eq!(
        notes_stored(&f, &key, "meetings/2026-10-30-india-sync.md")?,
        json!(true)
    );
    assert_eq!(
        notes_stored(&f, &key, "meetings/2026-10-29-india-sync.md")?,
        json!(false)
    );
    Ok(())
}

/// The evening-Pacific case: notes titled 2026/11/06 21:28 PST, which is 05:28 UTC on the 7th,
/// are the own notes of a record dated the 7th whose event starts at 05:30 UTC. Control: a build
/// that compares the written day with the record's date finds the 6th and fails.
#[test]
fn evening_pacific_notes_match_their_event_across_the_utc_day() -> Result<()> {
    let f = Fixture::new()?;
    let late = "gcal:primary/late0series_20261107T053000Z";
    let id = "1eveningnotes000000000000000";
    let key = format!("drive:{id}");
    f.window(
        "20261107T120000Z-0000",
        &[
            (
                "calendar",
                event(
                    late,
                    "2026-11-07T05:30:00Z",
                    "2026-11-07T06:00:00Z",
                    "Late sync",
                ),
            ),
            gemini(id, "Late sync - 2026/11/06 21:28 PST - Notes by Gemini"),
        ],
    )?;
    f.record(
        "meetings/2026-11-07-late-sync.md",
        &meeting("2026-11-07", &key, Some(late)),
    )?;
    assert_eq!(
        notes_stored(&f, &key, "meetings/2026-11-07-late-sync.md")?,
        json!(true)
    );
    Ok(())
}

/// With an event, notes count within 60 minutes of its start: notes titled 30 minutes before the
/// 30th's 17:30 UTC start are its own, and notes titled 90 minutes before are not, though both
/// are written on its date. Control: a build that compares days takes the second and fails.
#[test]
fn notes_count_within_sixty_minutes_of_their_event_s_start() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let near = "1nearnotes000000000000000000";
    let far = "1farnotes0000000000000000000";
    f.window(
        "20261030T190000Z-0000",
        &[
            gemini(near, "Weekly sync - 2026/10/30 10:00 PDT - Notes by Gemini"),
            gemini(far, "Weekly sync - 2026/10/30 09:00 PDT - Notes by Gemini"),
        ],
    )?;
    let near = format!("drive:{near}");
    let far = format!("drive:{far}");
    f.record(
        "meetings/2026-10-30-sync-near.md",
        &meeting("2026-10-30", &near, Some(EVENT_30)),
    )?;
    f.record(
        "meetings/2026-10-30-sync-far.md",
        &meeting("2026-10-30", &far, Some(EVENT_30)),
    )?;
    assert_eq!(
        notes_stored(&f, &near, "meetings/2026-10-30-sync-near.md")?,
        json!(true)
    );
    assert_eq!(
        notes_stored(&f, &far, "meetings/2026-10-30-sync-far.md")?,
        json!(false)
    );
    Ok(())
}

/// With no event, notes count when the record's date is the title's day as written or its UTC
/// day: notes titled 2026/11/06 21:28 PST are the own notes of a record dated the 6th and of one
/// dated the 7th, and not of one dated the 8th, which matches neither. A title in a GMT offset,
/// `GMT-08:00`, reads the same. Control: a build that compares only the written day misses the
/// UTC-dated record.
#[test]
fn notes_with_no_event_count_on_their_written_day_or_their_utc_day() -> Result<()> {
    let f = Fixture::new()?;
    let pst = "1pstnotes0000000000000000000";
    let offset = "1offsetnotes0000000000000000";
    f.window(
        "20261107T120000Z-0000",
        &[
            gemini(pst, "Late sync - 2026/11/06 21:28 PST - Notes by Gemini"),
            gemini(
                offset,
                "Late sync - 2026/11/06 21:28 GMT-08:00 - Notes by Gemini",
            ),
        ],
    )?;
    let pst = format!("drive:{pst}");
    let offset = format!("drive:{offset}");
    for date in ["2026-11-06", "2026-11-07", "2026-11-08"] {
        f.record(
            &format!("meetings/{date}-late-sync.md"),
            &meeting(date, &pst, None),
        )?;
    }
    f.record(
        "meetings/2026-11-07-offset-sync.md",
        &meeting("2026-11-07", &offset, None),
    )?;
    for (date, own) in [
        ("2026-11-06", true),
        ("2026-11-07", true),
        ("2026-11-08", false),
    ] {
        assert_eq!(
            notes_stored(&f, &pst, &format!("meetings/{date}-late-sync.md"))?,
            json!(own),
            "{date}"
        );
    }
    assert_eq!(
        notes_stored(&f, &offset, "meetings/2026-11-07-offset-sync.md")?,
        json!(true)
    );
    Ok(())
}

/// A transcript whose named start falls within the span of the meeting's Calendar event is its
/// own; one whose start matches another event that day, the planning call, is not. Control: a
/// build that compares days instead of the event match takes the second and fails.
#[test]
fn a_transcript_is_its_meeting_s_own_by_the_event_match_not_the_day() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let inside = "1transcriptin000000000000000";
    let other = "1transcriptout00000000000000";
    f.window(
        "20261030T190000Z-0000",
        &[
            (
                "calendar",
                event(
                    "gcal:primary/plan0series_20261030T140000Z",
                    "2026-10-30T14:00:00Z",
                    "2026-10-30T14:30:00Z",
                    "Planning",
                ),
            ),
            (
                "drive",
                notes(
                    inside,
                    TRANSCRIPTS,
                    "2026-10-30T18:50:00Z",
                    "Standup transcript",
                    "Ada: the release is on track.\nRecorded from audio-20261030173500.mp3",
                ),
            ),
            (
                "drive",
                notes(
                    other,
                    TRANSCRIPTS,
                    "2026-10-30T18:55:00Z",
                    "Planning transcript",
                    "Ada: the plan holds.\nRecorded from audio-20261030140200.mp3",
                ),
            ),
        ],
    )?;
    let inside = format!("drive:{inside}");
    let other = format!("drive:{other}");
    f.record(
        "meetings/2026-10-30-sync-inside.md",
        &meeting("2026-10-30", &inside, Some(EVENT_30)),
    )?;
    f.record(
        "meetings/2026-10-30-sync-other.md",
        &meeting("2026-10-30", &other, Some(EVENT_30)),
    )?;
    assert_eq!(
        notes_stored(&f, &inside, "meetings/2026-10-30-sync-inside.md")?,
        json!(true)
    );
    assert_eq!(
        notes_stored(&f, &other, "meetings/2026-10-30-sync-other.md")?,
        json!(false)
    );
    Ok(())
}

/// A transcript started at 2026-11-07T05:30Z, cited by records with no event time dated the 6th,
/// the 7th and the 8th, and `extract.toml` with the transcript streams and `zone_line`.
fn late_call(f: &Fixture, zone_line: &str) -> Result<String> {
    let id = "1latecall0000000000000000000";
    f.window(
        "20261107T120000Z-0000",
        &[(
            "drive",
            notes(
                id,
                TRANSCRIPTS,
                "2026-11-07T07:10:00Z",
                "Late call transcript",
                "Ada: the build is green.\nRecorded from audio-20261107053000.mp3",
            ),
        )],
    )?;
    let key = format!("drive:{id}");
    for date in ["2026-11-06", "2026-11-07", "2026-11-08"] {
        f.record(
            &format!("meetings/{date}-late-call.md"),
            &meeting(date, &key, None),
        )?;
    }
    f.file(
        "extract.toml",
        &format!("[meetings]\ntranscript_streams = [\"{TRANSCRIPTS}\"]\n{zone_line}"),
    )?;
    Ok(key)
}

/// The `notes_stored` of the late call's records dated the 6th, the 7th and the 8th.
fn late_call_days(f: &Fixture, key: &str) -> Result<Vec<Value>> {
    ["2026-11-06", "2026-11-07", "2026-11-08"]
        .iter()
        .map(|date| notes_stored(f, key, &format!("meetings/{date}-late-call.md")))
        .collect()
}

/// For a record with no event time, a transcript counts when the record's date is its start's
/// day in `[meetings] zone` or in UTC: with `America/Los_Angeles`, the start 2026-11-07T05:30Z
/// is the 6th there and the 7th in UTC, so it is the own transcript of the records dated the 6th
/// and the 7th, and not of the one dated the 8th. Control: a build that reads the day in `UTC`
/// only misses the 6th and fails.
#[test]
fn a_transcript_with_no_event_counts_on_its_day_in_the_meetings_zone_or_utc() -> Result<()> {
    let f = Fixture::new()?;
    let key = late_call(&f, "zone = \"America/Los_Angeles\"\n")?;
    assert_eq!(
        late_call_days(&f, &key)?,
        vec![json!(true), json!(true), json!(false)]
    );
    Ok(())
}

/// `[meetings] zone` is an IANA name: one that names no zone makes `thread --unit` refuse, as an
/// unknown key does, and a file without it reads `UTC`, so the same transcript is the 7th's own
/// only.
#[test]
fn a_zone_that_is_no_iana_name_is_refused_and_none_reads_utc() -> Result<()> {
    let f = Fixture::new()?;
    let key = late_call(&f, "zone = \"Mars/Olympus_Mons\"\n")?;
    let refused = f.ctx(&["thread", "--unit", &key])?;
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stdout);
    assert!(
        said.contains("extract.toml")
            && said.contains("Mars/Olympus_Mons")
            && said.contains("IANA"),
        "{refused:?}"
    );
    f.file(
        "extract.toml",
        &format!("[meetings]\ntranscript_streams = [\"{TRANSCRIPTS}\"]\n"),
    )?;
    assert_eq!(
        late_call_days(&f, &key)?,
        vec![json!(false), json!(true), json!(false)]
    );
    Ok(())
}
