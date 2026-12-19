//! Whether a meeting's cited threads hold its own notes or transcript, with no read and no write:
//! the test the thread ingest applies too.

use anyhow::Result;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};

use crate::thread::{notes_time, Titled};

/// How far from a Calendar event's start notes or a transcript may be and still be that
/// meeting's, as the thread ingest matches a transcript to its event.
pub(super) const MEETING_SLACK: TimeDelta = TimeDelta::minutes(60);

/// What a meeting is read against: its date, the streams whose messages are transcripts, and
/// the zone a meeting that cites no Calendar event reads a transcript's day in.
pub(super) struct Meeting<'a> {
    pub(super) date: NaiveDate,
    pub(super) transcript_streams: &'a [String],
    pub(super) zone: chrono_tz::Tz,
}

/// Whether `messages`, the titled stored messages of the threads a meeting cites, hold its own
/// notes or transcript.
///
/// With a Calendar event among them (a message with an `event_end`), its own are those made at
/// that event: the notes title's time, read in its zone, or a transcript's recording start (the
/// start its text names, or else its time), within the event's span or within
/// [`MEETING_SLACK`] of its start. Notes whose zone gives no time count on the day written.
///
/// With no event, notes count when the meeting's date is the day their title gives or that
/// time's UTC day, and a transcript when its recording start falls on the date in `zone` or in
/// UTC. A meeting may be dated by either day, and accepting both only leaves a meeting
/// unmarked.
///
/// # Errors
///
/// Returns an error when the notes title pattern does not build.
pub(super) fn holds_own_notes(meeting: &Meeting<'_>, messages: &[&Titled]) -> Result<bool> {
    let events: Vec<(DateTime<Utc>, DateTime<Utc>)> = messages
        .iter()
        .filter_map(|message| message.event_end.map(|ends| (message.ts, ends)))
        .collect();
    let at_event = |at: DateTime<Utc>| {
        events.iter().any(|&(begins, ends)| {
            (begins <= at && at <= ends) || (begins - at).abs() <= MEETING_SLACK
        })
    };
    let on_date = |at: DateTime<Utc>| at.date_naive() == meeting.date;
    for message in messages {
        if let Some(notes) = notes_time(&message.title)? {
            let own = match notes.at {
                Some(at) if !events.is_empty() => at_event(at),
                Some(at) => notes.day == meeting.date || on_date(at),
                None => notes.day == meeting.date,
            };
            if own {
                return Ok(true);
            }
            continue;
        }
        if !meeting.transcript_streams.contains(&message.stream) {
            continue;
        }
        let start = message.recording_start.unwrap_or(message.ts);
        let own = if events.is_empty() {
            start.with_timezone(&meeting.zone).date_naive() == meeting.date || on_date(start)
        } else {
            at_event(start)
        };
        if own {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use chrono::{DateTime, NaiveDate, Utc};

    use super::{holds_own_notes, Meeting};
    use crate::thread::Titled;

    fn at(text: &str) -> Result<DateTime<Utc>> {
        Ok(DateTime::parse_from_rfc3339(text)?.to_utc())
    }

    fn message(title: &str, stream: &str, ts: &str, start: Option<&str>) -> Result<Titled> {
        Ok(Titled {
            pointer: format!("echo:{title}"),
            ts: at(ts)?,
            stream: stream.to_owned(),
            title: title.to_owned(),
            recording_start: start.map(at).transpose()?,
            event_end: None,
        })
    }

    /// The evening call of 2026-11-17 in the Pacific zone, 00:30 to 01:30 UTC on 2026-11-18.
    fn event() -> Result<Titled> {
        Ok(Titled {
            event_end: Some(at("2026-11-18T01:30:00Z")?),
            ..message("Evening review", "primary", "2026-11-18T00:30:00Z", None)?
        })
    }

    fn meeting<'a>(date: &str, streams: &'a [String], zone: chrono_tz::Tz) -> Result<Meeting<'a>> {
        Ok(Meeting {
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d")?,
            transcript_streams: streams,
            zone,
        })
    }

    /// With an event, a transcript is the meeting's own when recorded inside the event or within
    /// an hour of its start, and notes when their title's time is: 30 minutes before counts, 90
    /// does not, and notes on the meeting's own date but hours before the event do not. Notes
    /// whose zone gives no time count on the day written.
    #[test]
    fn with_an_event_its_own_are_those_at_it() -> Result<()> {
        let streams = ["transcripts".to_owned()];
        let meeting = meeting("2026-11-17", &streams, chrono_tz::Tz::UTC)?;
        let event = event()?;
        for (start, own) in [
            ("2026-11-18T00:32:00Z", true),
            ("2026-11-18T00:00:00Z", true),
            ("2026-11-17T23:30:00Z", true),
            ("2026-11-17T23:00:00Z", false),
            ("2026-11-18T02:31:00Z", false),
        ] {
            let transcript = message("A transcript", "transcripts", start, Some(start))?;
            assert_eq!(
                holds_own_notes(&meeting, &[&event, &transcript])?,
                own,
                "{start}"
            );
        }
        for (title, own) in [
            (
                "Evening review - 2026/11/17 16:40 PST - Notes by Gemini",
                true,
            ),
            (
                "Evening review - 2026/11/17 10:00 PST - Notes by Gemini",
                false,
            ),
            (
                "Evening review - 2026/11/17 10:00 IST - Notes by Gemini",
                true,
            ),
        ] {
            let notes = message(title, "docs", "2026-11-18T03:00:00Z", None)?;
            assert_eq!(
                holds_own_notes(&meeting, &[&event, &notes])?,
                own,
                "{title}"
            );
        }
        Ok(())
    }

    /// With no event, notes count on the day their title gives or that time's UTC day, and a
    /// transcript on its start's day in the tree's zone or in UTC; a zone that gives no time
    /// keeps the written day only.
    #[test]
    fn with_no_event_either_day_counts() -> Result<()> {
        let streams = ["transcripts".to_owned()];
        let notes = message(
            "Weekly sync - 2026/11/18 17:55 PST - Notes by Gemini",
            "docs",
            "2026-11-19T02:30:00Z",
            None,
        )?;
        for (date, own) in [
            ("2026-11-18", true),
            ("2026-11-19", true),
            ("2026-11-20", false),
        ] {
            let meeting = meeting(date, &streams, chrono_tz::Tz::UTC)?;
            assert_eq!(holds_own_notes(&meeting, &[&notes])?, own, "{date}");
        }
        let unknown_zone = message(
            "Weekly sync - 2026/11/18 23:00 IST - Notes by Gemini",
            "docs",
            "2026-11-19T02:30:00Z",
            None,
        )?;
        for (date, own) in [("2026-11-18", true), ("2026-11-19", false)] {
            let meeting = meeting(date, &streams, chrono_tz::Tz::UTC)?;
            assert_eq!(holds_own_notes(&meeting, &[&unknown_zone])?, own, "{date}");
        }
        let transcript = message(
            "A transcript",
            "transcripts",
            "2026-11-18T02:10:00Z",
            Some("2026-11-18T00:32:00Z"),
        )?;
        for (date, zone, own) in [
            ("2026-11-17", chrono_tz::America::Los_Angeles, true),
            ("2026-11-18", chrono_tz::America::Los_Angeles, true),
            ("2026-11-17", chrono_tz::Tz::UTC, false),
            ("2026-11-16", chrono_tz::America::Los_Angeles, false),
        ] {
            let meeting = meeting(date, &streams, zone)?;
            assert_eq!(
                holds_own_notes(&meeting, &[&transcript])?,
                own,
                "{date} {zone}"
            );
        }
        let elsewhere = message(
            "A document",
            "docs",
            "2026-11-17T18:00:00Z",
            Some("2026-11-17T18:00:00Z"),
        )?;
        let meeting = meeting("2026-11-17", &streams, chrono_tz::Tz::UTC)?;
        assert!(!holds_own_notes(&meeting, &[&elsewhere])?);
        Ok(())
    }
}
