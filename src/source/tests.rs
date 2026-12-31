//! Unit tests of the source protocol's validation.

use anyhow::{Context as _, Result};
use chrono::{Duration, TimeZone as _, Utc};

use super::{
    cursor_time, window_start, FetchRequest, Message, Op, Request, Session, SourceRef,
    StreamStatus, TokenCursor, PROTOCOL_VERSION,
};
use crate::pointer::Schemes;
use crate::record::Record;

fn request() -> Result<Request> {
    let window_end = Utc
        .timestamp_opt(1_700_000_000, 0)
        .single()
        .context("constructing test timestamp")?;
    Ok(Request::Fetch(FetchRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "echo".to_owned(),
            kind: "echo".to_owned(),
            scheme: "echo".to_owned(),
        },
        config: serde_json::json!({ "streams": ["C0EXAMPLE01"] }),
        window_end,
        backfill_hours: 24,
        cursors: std::collections::BTreeMap::default(),
        discovered: Vec::new(),
        state_dir: std::env::temp_dir(),
        exclude: Vec::new(),
    }))
}

fn hello() -> Message {
    Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: "echo".to_owned(),
        ops: vec![Op::Fetch],
        verbatim: true,
        streams: vec!["C0EXAMPLE01".to_owned()],
        unlisted: false,
    }
}

fn record() -> Result<Record> {
    let ts = Utc
        .timestamp_opt(1_699_999_999, 0)
        .single()
        .context("constructing record timestamp")?;
    Ok(Record {
        pointer: "echo:C0EXAMPLE01/record".to_owned(),
        stream: "C0EXAMPLE01".to_owned(),
        ts,
        label: None,
        author: None,
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: "record".to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: serde_json::Value::Null,
    })
}

#[test]
fn errored_stream_end_cannot_propose_a_cursor() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    let mut session = Session::new(&request, &schemes);
    session.accept(hello())?;
    let rejected = session.accept(Message::StreamEnd {
        stream: "C0EXAMPLE01".to_owned(),
        status: StreamStatus::Error,
        cursor: Some("unexpected".to_owned()),
        error: Some("failed".to_owned()),
        stopped: false,
    });
    let error = rejected.err().context("errored stream accepted a cursor")?;
    let outcome = session.finish(Err(error));

    let stream = outcome
        .streams
        .get("C0EXAMPLE01")
        .context("failed stream is recorded")?;
    assert_eq!(stream.status, StreamStatus::Error);
    assert_eq!(stream.cursor, None);
    Ok(())
}

#[test]
fn records_after_stream_end_fail_the_stream() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    let mut session = Session::new(&request, &schemes);
    session.accept(hello())?;
    session.accept(Message::StreamEnd {
        stream: "C0EXAMPLE01".to_owned(),
        status: StreamStatus::Ok,
        cursor: Some("cursor".to_owned()),
        error: None,
        stopped: false,
    })?;
    let rejected = session.accept(Message::Record(Box::new(record()?)));
    let error = rejected
        .err()
        .context("record after stream end was accepted")?;
    let outcome = session.finish(Err(error));

    let stream = outcome
        .streams
        .get("C0EXAMPLE01")
        .context("failed stream is recorded")?;
    assert_eq!(stream.status, StreamStatus::Error);
    assert_eq!(stream.cursor, None);
    Ok(())
}

/// A `stream_end` with no `stopped` read to its end, as every source written before the
/// field did; one with `"stopped": true` stopped short. A stream that read to its end is
/// written without the field, so its wire form is the one protocol 1 always had.
#[test]
fn a_stream_end_read_to_its_end_unless_it_says_it_stopped() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    for (line, stopped) in [
        (
            r#"{"type":"stream_end","stream":"C0EXAMPLE01","status":"ok","cursor":"c"}"#,
            false,
        ),
        (
            r#"{"type":"stream_end","stream":"C0EXAMPLE01","status":"ok","cursor":"c","stopped":true}"#,
            true,
        ),
    ] {
        let message: Message = serde_json::from_str(line)?;
        let written = serde_json::to_value(&message)?;
        assert_eq!(
            written.get("stopped"),
            stopped.then_some(&serde_json::Value::Bool(true)),
            "{written}"
        );
        let mut session = Session::new(&request, &schemes);
        session.accept(hello())?;
        session.accept(message)?;
        let outcome = session.finish(Ok(()));
        let stream = outcome
            .streams
            .get("C0EXAMPLE01")
            .context("the stream ended")?;
        assert_eq!(stream.status, StreamStatus::Ok);
        assert_eq!(stream.stopped, stopped, "{line}");
    }
    Ok(())
}

#[test]
fn retirement_ends_a_planned_stream_without_a_cursor_or_result() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    let mut session = Session::new(&request, &schemes);
    session.accept(hello())?;
    let line = r#"{"type":"stream_retired","stream":"C0EXAMPLE01"}"#;
    let retired: Message = serde_json::from_str(line)?;
    assert_eq!(serde_json::to_string(&retired)?, line);
    session.accept(retired)?;
    let outcome = session.finish(Ok(()));
    assert!(!outcome.has_errors(), "{outcome:?}");
    assert!(outcome.streams.is_empty(), "{outcome:?}");
    Ok(())
}

#[test]
fn retirement_rejects_an_already_ended_stream_or_one_that_emitted_records() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    let retired: Message =
        serde_json::from_str(r#"{"type":"stream_retired","stream":"C0EXAMPLE01"}"#)?;
    for prior in [
        Message::StreamEnd {
            stream: "C0EXAMPLE01".to_owned(),
            status: StreamStatus::Ok,
            cursor: Some("cursor".to_owned()),
            error: None,
            stopped: false,
        },
        retired.clone(),
        Message::Record(Box::new(record()?)),
    ] {
        let mut session = Session::new(&request, &schemes);
        session.accept(hello())?;
        session.accept(prior)?;
        let error = session
            .accept(retired.clone())
            .err()
            .context("invalid retirement accepted")?;
        assert!(session.finish(Err(error)).has_errors());
    }
    Ok(())
}

/// Every answer quotes a record's pointer whole, so a source may not name one, or a
/// thread, longer than `MAX_POINTER_BYTES`.
#[test]
fn a_pointer_longer_than_the_bound_is_refused() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    let mut session = Session::new(&request, &schemes);
    session.accept(hello())?;
    let mut long = record()?;
    long.pointer = format!("echo:C0EXAMPLE01/{}", "x".repeat(super::MAX_POINTER_BYTES));
    let mut threaded = record()?;
    threaded.thread = Some(long.pointer.clone());
    assert!(session.accept(Message::Record(Box::new(long))).is_err());
    assert!(session.accept(Message::Record(Box::new(threaded))).is_err());
    assert!(session.accept(Message::Record(Box::new(record()?))).is_ok());
    Ok(())
}

/// A `hello` with no `unlisted` lists the source's streams, as every source written before the
/// field did; one with `"unlisted": true` says the source could list none of them, which the
/// outcome carries while its stream list stays empty and nothing fails. A hello that listed its
/// streams is written without the field.
#[test]
fn a_hello_lists_its_streams_unless_it_says_they_are_unlisted() -> Result<()> {
    let request = request()?;
    let schemes = Schemes::new(["echo".to_owned()]);
    for (line, unlisted) in [
        (
            r#"{"type":"hello","protocol":1,"scheme":"echo","ops":["fetch"],"verbatim":true,"streams":[]}"#,
            false,
        ),
        (
            r#"{"type":"hello","protocol":1,"scheme":"echo","ops":["fetch"],"verbatim":true,"streams":[],"unlisted":true}"#,
            true,
        ),
    ] {
        let message: Message = serde_json::from_str(line)?;
        let written = serde_json::to_value(&message)?;
        assert_eq!(
            written.get("unlisted"),
            unlisted.then_some(&serde_json::Value::Bool(true)),
            "{written}"
        );
        let mut session = Session::new(&request, &schemes);
        session.accept(message)?;
        let outcome = session.finish(Ok(()));
        assert_eq!(outcome.unlisted, unlisted, "{line}");
        assert!(outcome.streams.is_empty());
        assert!(!outcome.has_errors(), "{:?}", outcome.error);
    }
    Ok(())
}

/// v0.5.0 and later write a Gmail or Drive cursor as the time the stream is stored through and
/// what the last listing saw. After a rollback, this release lists the hour before that time
/// again, as those releases do, its first instant included.
#[test]
fn a_cursor_of_v0_5_lists_again_from_an_hour_before_its_time() -> Result<()> {
    let at = |hour| {
        Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
            .single()
            .context("constructing a cursor's time")
    };
    let from = at(17)? - Duration::seconds(1);
    for cursor in [
        "2026-10-25T18:00:00Z;",
        "2026-10-25T18:00:00Z;18f0a1,18f0a2",
        "2026-10-25T18:00:00Z;1AbC@2026-10-25T17:30:00Z,1DeF@2026-10-25T17:45:00.123Z",
    ] {
        assert_eq!(
            TokenCursor::parse(cursor),
            TokenCursor::Time(from),
            "{cursor}"
        );
        assert_eq!(
            window_start(Some(cursor), Utc::now(), 24)?,
            from,
            "the Meet folder's stream reads {cursor}"
        );
        assert_eq!(
            cursor_time(cursor),
            Some(at(18)?),
            "a rewind takes the stream as stored through its time: {cursor}"
        );
    }
    assert_eq!(
        window_start(Some("2026-10-25T18:00:00Z"), Utc::now(), 24)?,
        at(18)?,
        "a bare time is where the stream goes on"
    );
    assert_eq!(
        TokenCursor::parse("a;b@2026-10-25T18:00:00Z"),
        TokenCursor::Token {
            token: "a;b",
            stored_through: Some(at(18)?),
        },
        "a token that holds the separator is still a token"
    );
    Ok(())
}
