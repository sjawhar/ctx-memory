use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::super::StreamStatus;
use super::*;
use crate::api::google::fake_google::{FakeGoogle, McpReply, McpRoute};
use crate::api::google::usage::FILE as USAGE_FILE;

/// The calendar's side of `list_events`: each listing answers the next events it was given, and
/// is recorded with its arguments.
#[derive(Default)]
struct FakeCalendarApi {
    /// The arguments of each listing, in order.
    calls: RefCell<Vec<Value>>,
    /// The events each listing answers, in order; a listing past the last answers none.
    listings: RefCell<Vec<Vec<Value>>>,
}

impl CalendarApi for FakeCalendarApi {
    fn list_events(&self, arguments: Value) -> Result<Vec<Value>> {
        self.calls.borrow_mut().push(arguments);
        let mut listings = self.listings.borrow_mut();
        if listings.is_empty() {
            return Ok(Vec::new());
        }
        Ok(listings.remove(0))
    }
}

impl FakeCalendarApi {
    /// The calendar each listing asked for, in order.
    fn asked(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter_map(|arguments| arguments.get("calendarId").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    /// Argument `name` of listing `index`.
    fn argument(&self, index: usize, name: &str) -> Option<Value> {
        self.calls
            .borrow()
            .get(index)
            .and_then(|arguments| arguments.get(name))
            .cloned()
    }
}

fn api(listings: Vec<Vec<Value>>) -> FakeCalendarApi {
    FakeCalendarApi {
        listings: RefCell::new(listings),
        ..FakeCalendarApi::default()
    }
}

/// A meeting earlier on the day the window ends.
fn meeting() -> Value {
    event(
        "EVENT-EXAMPLE",
        "2026-10-25T09:00:00Z",
        "2026-10-25T10:00:00Z",
        None,
    )
}

/// A meeting a week after the window ends.
fn upcoming() -> Value {
    event(
        "EVENT-LATER",
        "2026-11-02T09:00:00Z",
        "2026-11-02T10:00:00Z",
        None,
    )
}

/// One event as `list_events` gives it, with the times and status a test needs.
fn event(id: &str, start: &str, end: &str, status: Option<&str>) -> Value {
    json!({
        "id": id,
        "status": status.unwrap_or("confirmed"),
        "summary": "Weekly sync",
        "created": "2026-10-01T12:00:00Z",
        "updated": "2026-10-25T17:00:00Z",
        "start": {"dateTime": start, "timeZone": "Europe/London"},
        "end": {"dateTime": end, "timeZone": "Europe/London"},
        "location": "Meet",
        "description": "Agenda in the doc.",
        "organizer": {"displayName": "Ada Lovelace", "email": "ada@example.com"},
        "attendees": [
            {"email": "ada@example.com", "displayName": "Ada Lovelace", "responseStatus": "accepted"},
            {"email": "alice@example.com", "responseStatus": "needsAction"}
        ],
        "htmlLink": "https://calendar.google.com/event?eid=EXAMPLE",
        "eventType": "DEFAULT"
    })
}

/// `event` with `field` set to `value`.
fn with(mut event: Value, field: &str, value: Value) -> Value {
    if let Some(fields) = event.as_object_mut() {
        fields.insert(field.to_owned(), value);
    }
    event
}

/// `event` changed at `updated`: moved to a new room, as Google then lists it.
fn edited(event: Value, updated: &str) -> Value {
    with(
        with(event, "summary", json!("Weekly sync, new room")),
        "updated",
        json!(updated),
    )
}

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct ScratchDir(PathBuf);

impl Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ScratchRequest {
    request: FetchRequest,
    dir: ScratchDir,
}

impl Deref for ScratchRequest {
    type Target = FetchRequest;

    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

impl DerefMut for ScratchRequest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.request
    }
}

/// A state directory of its own, as each tree's source has.
fn scratch() -> Result<ScratchDir> {
    loop {
        let suffix = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ctx-calendar-{}-{suffix}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(ScratchDir(dir)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", dir.display()));
            }
        }
    }
}

fn request(cursor: Option<&str>) -> Result<ScratchRequest> {
    let dir = scratch()?;
    let request = request_in(cursor, &dir)?;
    Ok(ScratchRequest { request, dir })
}

fn request_in(cursor: Option<&str>, state_dir: &Path) -> Result<FetchRequest> {
    let mut cursors = BTreeMap::new();
    if let Some(cursor) = cursor {
        cursors.insert("team@example.com".to_owned(), cursor.to_owned());
    }
    Ok(FetchRequest {
        protocol: PROTOCOL_VERSION,
        source: super::super::SourceRef {
            id: "calendar".to_owned(),
            kind: "calendar".to_owned(),
            scheme: "gcal".to_owned(),
        },
        config: json!({"calendars": ["team@example.com"]}),
        window_end: DateTime::parse_from_rfc3339("2026-10-25T18:00:00Z")?.with_timezone(&Utc),
        backfill_hours: 24,
        cursors,
        discovered: Vec::new(),
        state_dir: state_dir.to_owned(),
        exclude: Vec::new(),
    })
}

/// A request for the fetch after the one whose state is in `state_dir`, as the fetches of one
/// tree share it.
fn request_after(cursor: &str, state_dir: &Path) -> Result<FetchRequest> {
    request_in(Some(cursor), state_dir)
}

#[test]
fn calendar_scratch_is_removed_on_return_error_and_unwind() -> Result<()> {
    let path;
    {
        let request = request(None)?;
        path = request.state_dir.clone();
        assert!(path.is_dir());
        std::fs::write(path.join("marker"), b"state")?;
        let after = request_after("2026-10-25T18:00:00Z", &path)?;
        drop(after);
        assert!(path.join("marker").is_file());
    }
    assert!(!path.exists());

    let mut error_path = PathBuf::new();
    let mut error_marker_written = false;
    let failed = (|| -> Result<()> {
        let request = request(None)?;
        error_path = request.state_dir.clone();
        std::fs::write(error_path.join("marker"), b"state")?;
        error_marker_written = true;
        Err(anyhow!("test error"))
    })();
    assert!(failed.is_err());
    assert!(error_marker_written);
    assert!(!error_path.exists());

    let mut panic_path = PathBuf::new();
    let mut panic_marker_written = false;
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        let request = request(None)?;
        panic_path = request.state_dir.clone();
        std::fs::write(panic_path.join("marker"), b"state")?;
        panic_marker_written = true;
        std::panic::resume_unwind(Box::new("test unwind"));
    }));
    assert!(unwound.is_err());
    assert!(panic_marker_written);
    assert!(!panic_path.exists());
    Ok(())
}

#[test]
fn first_fetch_keeps_its_scratch_until_its_owner_is_dropped() -> Result<()> {
    let (state_dir, cursor, _) = first_fetch(vec![meeting()])?;
    let path = state_dir.to_path_buf();
    assert!(path.join("emitted.json").is_file());
    let after = request_after(&cursor, &state_dir)?;
    drop(after);
    assert!(path.join("emitted.json").is_file());
    drop(state_dir);
    assert!(!path.exists());
    Ok(())
}

fn warnings(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// The error the first stream that failed ended with.
fn stream_error(messages: &[Message]) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            status: StreamStatus::Error,
            error,
            ..
        } => Some(error.clone().unwrap_or_default()),
        _ => None,
    })
}

fn ended_with_error(messages: &[Message]) -> bool {
    stream_error(messages).is_some()
}

/// Whether the first stream ended stopped short of the window end.
fn stopped(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        matches!(
            message,
            Message::StreamEnd {
                status: StreamStatus::Ok,
                stopped: true,
                ..
            }
        )
    })
}

/// Runs a fetch with the request's configuration, the content net's lists among it, and no
/// environment.
fn run_fetch<C: CalendarApi + ?Sized>(api: &C, request: &FetchRequest) -> Result<Vec<Message>> {
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
    let mut messages = Vec::new();
    fetch_with_api(request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

fn records(messages: &[Message]) -> Vec<Record> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

fn cursor(messages: &[Message]) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { cursor, .. } => cursor.clone(),
        _ => None,
    })
}

/// The cursor each stream ended with.
fn cursors(messages: &[Message]) -> BTreeMap<String, String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::StreamEnd {
                stream,
                cursor: Some(cursor),
                ..
            } => Some((stream.clone(), cursor.clone())),
            _ => None,
        })
        .collect()
}

/// One instance of a yearly all-day series, as a listing gives it.
fn birthday(year: i32) -> Value {
    json!({
        "id": format!("BIRTHDAY-EXAMPLE_{year}1103"),
        "status": "confirmed",
        "summary": "Ada Lovelace's birthday",
        "updated": "2026-01-05T10:00:00Z",
        "eventType": "BIRTHDAY",
        "recurringEventId": "BIRTHDAY-EXAMPLE",
        "originalStartTime": {"date": format!("{year}-11-03")},
        "start": {"date": format!("{year}-11-03")},
        "end": {"date": format!("{year}-11-04")}
    })
}

fn starts(records: &[Record]) -> Vec<String> {
    records
        .iter()
        .map(|record| record.ts.to_rfc3339_opts(SecondsFormat::Secs, true))
        .collect()
}

fn at(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
}

/// An event that lasts the whole of `date`.
fn all_day(id: &str, date: &str, next_date: &str) -> Value {
    json!({
        "id": id,
        "status": "confirmed",
        "summary": "Holiday",
        "updated": "2026-10-01T12:00:00Z",
        "start": {"date": date},
        "end": {"date": next_date}
    })
}

fn pointers(records: &[Record]) -> Vec<String> {
    records
        .iter()
        .map(|record| record.pointer.clone())
        .collect()
}

/// Runs a first fetch over `items`, with no cursor, and returns its state directory and the
/// cursor it proposed.
fn first_fetch(items: Vec<Value>) -> Result<(ScratchDir, String, Vec<Record>)> {
    let api = api(vec![items]);
    let request = request(None)?;
    let messages = run_fetch(&api, &request)?;
    let cursor = cursor(&messages).context("the first fetch moved on")?;
    Ok((request.dir, cursor, records(&messages)))
}

/// A client of the fake Google's Calendar MCP server, counting its requests in `usage` on a
/// clock stopped at the window end.
fn mcp(server: &FakeGoogle, usage: &Path) -> Result<Mcp> {
    let now = at("2026-10-25T18:00:00Z")?;
    Ok(Mcp::for_test(
        Product::Calendar,
        server.base(),
        "ya29.calendar-test",
        "0123456789ab",
        Usage::new(usage.to_path_buf(), "calendar".to_owned()),
        move || now,
    ))
}

/// The listings the fake Google's Calendar MCP server answered.
fn listings(server: &FakeGoogle) -> Result<Vec<Value>> {
    Ok(server
        .calls_of("list_events")?
        .into_iter()
        .map(|call| call.arguments)
        .collect())
}

#[test]
fn calendar_records_attendees_and_start_time() -> Result<()> {
    let api = api(vec![vec![meeting()]]);
    let request = request(None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let record = records.first().context("the listing produced a record")?;
    assert_eq!(
        record.ts.to_rfc3339_opts(SecondsFormat::Secs, true),
        "2026-10-25T09:00:00Z"
    );
    assert_eq!(record.pointer, "gcal:team@example.com/EVENT-EXAMPLE");
    assert_eq!(record.title.as_deref(), Some("Weekly sync"));
    assert_eq!(record.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(record.author_id.as_deref(), Some("ada@example.com"));
    assert_eq!(
        record.url.as_deref(),
        Some("https://calendar.google.com/event?eid=EXAMPLE")
    );
    assert_eq!(
        record.text,
        "When: 2026-10-25T09:00:00Z to 2026-10-25T10:00:00Z\n\
         Where: Meet\n\
         Attendees: Ada Lovelace <ada@example.com> (accepted), alice@example.com (needsAction)\n\
         \n\
         Agenda in the doc."
    );
    assert_eq!(record.raw, meeting());
    assert!(!record.context);
    Ok(())
}

#[test]
fn calendar_renders_both_times_in_utc() -> Result<()> {
    let api = api(vec![vec![event(
        "EVENT-OFFSET",
        "2026-10-25T09:00:00Z",
        "2026-10-25T03:30:00-07:00",
        None,
    )]]);
    let request = request(None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let record = records.first().context("the listing produced a record")?;
    assert!(
        record
            .text
            .starts_with("When: 2026-10-25T09:00:00Z to 2026-10-25T10:30:00Z"),
        "{}",
        record.text
    );
    Ok(())
}

#[test]
fn a_future_event_is_a_context_record() -> Result<()> {
    let api = api(vec![vec![upcoming()]]);
    let request = request(None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let record = records.first().context("the listing produced a record")?;
    assert!(record.context);
    assert_eq!(
        record.ts.to_rfc3339_opts(SecondsFormat::Secs, true),
        "2026-11-02T09:00:00Z"
    );
    Ok(())
}

/// A first fetch lists the calendar once, through Google's Calendar MCP server, from a day
/// before the backfill window's start to a day past the horizon, 400 days past the window end,
/// with times written without an offset and read in UTC, the most events a page holds, and every
/// event type; and follows every page with the arguments it began with. Its cursor is the window
/// end.
#[test]
fn a_listing_asks_for_its_span_in_utc_and_follows_every_page() -> Result<()> {
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "calendar",
            "list_events",
            McpReply::Structured(json!({"events": [meeting()], "nextPageToken": "page-2"})),
        )
        .when(|arguments| arguments.get("pageToken").is_none()),
        McpRoute::new(
            "calendar",
            "list_events",
            McpReply::Structured(json!({"events": [upcoming()]})),
        )
        .when(|arguments| arguments.get("pageToken") == Some(&json!("page-2"))),
    ])?;
    let usage = scratch()?;
    let request = request(None)?;
    let messages = run_fetch(&mcp(&server, &usage)?, &request)?;

    let span = json!({
        "calendarId": "team@example.com",
        "startTime": "2026-10-23T18:00:00",
        "endTime": "2027-11-30T18:00:00",
        "timeZone": "UTC",
        "pageSize": 250,
        "eventType": [
            "DEFAULT",
            "OUT_OF_OFFICE",
            "FOCUS_TIME",
            "WORKING_LOCATION",
            "BIRTHDAY",
            "FROM_GMAIL"
        ]
    });
    assert_eq!(
        listings(&server)?,
        [span.clone(), with(span, "pageToken", json!("page-2"))]
    );
    assert_eq!(
        pointers(&records(&messages)),
        [
            "gcal:team@example.com/EVENT-EXAMPLE",
            "gcal:team@example.com/EVENT-LATER"
        ]
    );
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));
    assert!(!stopped(&messages));
    Ok(())
}

/// With nothing new, a fetch of three calendars makes one `list_events` call for each and no
/// other, each counted once.
#[test]
fn a_fetch_with_nothing_new_makes_one_call_per_calendar() -> Result<()> {
    const CALENDARS: [&str; 3] = [
        "team@example.com",
        "ada@example.com",
        "holidays@example.com",
    ];
    let routes = CALENDARS
        .into_iter()
        .enumerate()
        .map(|(index, calendar)| {
            let listed = with(upcoming(), "id", json!(format!("EVENT-{index}")));
            McpRoute::new(
                "calendar",
                "list_events",
                McpReply::Structured(json!({"events": [listed]})),
            )
            .when(move |arguments| arguments.get("calendarId") == Some(&json!(calendar)))
        })
        .collect();
    let server = FakeGoogle::start_mcp(routes)?;
    let usage = scratch()?;
    let client = mcp(&server, &usage)?;
    let mut first = request(None)?;
    first.config = json!({ "calendars": CALENDARS });
    let first_messages = run_fetch(&client, &first)?;
    assert_eq!(records(&first_messages).len(), 3, "{first_messages:?}");
    let before = server.mcp_calls()?.len();

    let mut second = request_in(None, &first.state_dir)?;
    second.config = first.config.clone();
    second.cursors = cursors(&first_messages);
    let messages = run_fetch(&client, &second)?;

    let calls = server
        .mcp_calls()?
        .into_iter()
        .skip(before)
        .collect::<Vec<_>>();
    assert!(records(&messages).is_empty(), "{messages:?}");
    assert!(warnings(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursors(&messages).len(), 3, "{messages:?}");
    assert_eq!(
        calls
            .iter()
            .map(|call| (
                call.tool.as_str(),
                call.arguments.get("calendarId").and_then(Value::as_str)
            ))
            .collect::<Vec<_>>(),
        CALENDARS
            .iter()
            .map(|calendar| ("list_events", Some(*calendar)))
            .collect::<Vec<_>>()
    );
    let counted: Value = serde_json::from_slice(&std::fs::read(usage.join(USAGE_FILE))?)?;
    assert_eq!(
        counted
            .pointer("/2026-10-25/0123456789ab/products/calendar/requests")
            .and_then(Value::as_u64),
        Some(6),
        "{counted}"
    );
    Ok(())
}

/// A listing Google refuses ends the stream with its words, stores nothing and leaves the cursor
/// and the list of recorded events as they were, so the next fetch lists the same span again.
#[test]
fn a_listing_google_refuses_leaves_the_cursor_alone() -> Result<()> {
    let server = FakeGoogle::start_mcp(vec![McpRoute::new(
        "calendar",
        "list_events",
        McpReply::tool_error("Requested entity was not found."),
    )])?;
    let usage = scratch()?;
    let request = request(Some("2026-10-25T12:00:00Z"))?;
    let messages = run_fetch(&mcp(&server, &usage)?, &request)?;

    assert!(records(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursor(&messages), None);
    let error = stream_error(&messages).context("the stream ended with an error")?;
    assert!(error.contains("Requested entity was not found."), "{error}");
    assert!(!request.state_dir.join(EMITTED_FILE).exists());
    Ok(())
}

/// Each cursor form a deployed build wrote is read as the time it carries, and the fetch lists
/// from a day before it and names the bare window end. 0.3.9 wrote a sync token with the time the
/// calendar is stored through beside it, and the bare window end when a listing gave no token;
/// v0.4.22 wrote both, and a rewind handed it the time to list from with the token it kept and the
/// time its catch-up began.
#[test]
fn each_cursor_a_deployed_build_wrote_lists_from_the_time_it_carries() -> Result<()> {
    for (build, stored) in [
        (
            "0.3.9",
            "CPjX5sTq_I8DEPjX5sTq_I8DGAUgAA==@2026-10-24T06:00:00Z",
        ),
        ("0.3.9", "2026-10-24T06:00:00Z"),
        (
            "v0.4.22",
            "CPjX5sTq_I8DEPjX5sTq_I8DGAUgAA==@2026-10-24T06:00:00Z",
        ),
        ("v0.4.22", "2026-10-24T06:00:00Z"),
        (
            "v0.4.22",
            "2026-10-20T00:00:00Z/2026-10-24T06:00:00Z#CPjX5sTq_I8DEPjX5sTq_I8DGAUgAA==",
        ),
    ] {
        let api = api(vec![vec![upcoming()]]);
        let request = request(Some(stored))?;
        let messages = run_fetch(&api, &request)?;

        let case = format!("{build} {stored}");
        assert!(!ended_with_error(&messages), "{case}: {messages:?}");
        assert_eq!(api.calls.borrow().len(), 1, "{case}");
        assert_eq!(
            api.argument(0, "startTime"),
            Some(json!("2026-10-23T06:00:00")),
            "{case}"
        );
        assert_eq!(
            api.argument(0, "endTime"),
            Some(json!("2027-11-30T18:00:00")),
            "{case}"
        );
        assert_eq!(
            pointers(&records(&messages)),
            ["gcal:team@example.com/EVENT-LATER"],
            "{case}"
        );
        assert_eq!(
            cursor(&messages).as_deref(),
            Some("2026-10-25T18:00:00Z"),
            "{case}"
        );
    }
    Ok(())
}

/// A bare sync token, which a build older than 0.3.9 wrote, names no time to list from, and
/// Google's MCP server takes no token: the stream stops, asking for a rewind, lists nothing and
/// keeps its cursor.
#[test]
fn a_bare_sync_token_stops_the_stream_asking_for_a_rewind() -> Result<()> {
    let api = api(vec![vec![upcoming()]]);
    let request = request(Some("CPjX5sTq_I8DEPjX5sTq_I8DGAUgAA=="))?;
    let messages = run_fetch(&api, &request)?;

    assert!(api.calls.borrow().is_empty());
    assert!(records(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursor(&messages), None);
    let error = stream_error(&messages).context("the stream ended with an error")?;
    assert!(error.contains("[[ingest.rewind]]"), "{error}");
    assert!(!error.contains("CPjX5sTq"), "{error}");
    Ok(())
}

/// A calendar whose cursor is more than seven days behind the window end lists one slice of
/// seven days, records what starts in it, names the slice's end and stops; the next fetch lists on
/// from there.
#[test]
fn a_calendar_more_than_a_week_behind_lists_one_slice_and_stops_at_its_end() -> Result<()> {
    let in_slice = event(
        "EVENT-IN-SLICE",
        "2026-10-16T09:00:00Z",
        "2026-10-16T10:00:00Z",
        None,
    );
    // Google answers to a day past the slice's end.
    let after_slice = event(
        "EVENT-AFTER-SLICE",
        "2026-10-22T12:00:00Z",
        "2026-10-22T13:00:00Z",
        None,
    );
    let api = api(vec![
        vec![in_slice, after_slice.clone()],
        vec![after_slice, upcoming()],
    ]);
    let request = request(Some("2026-10-15T00:00:00Z"))?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(
        api.argument(0, "startTime"),
        Some(json!("2026-10-14T00:00:00"))
    );
    assert_eq!(
        api.argument(0, "endTime"),
        Some(json!("2026-10-23T00:00:00"))
    );
    assert_eq!(
        pointers(&records(&messages)),
        ["gcal:team@example.com/EVENT-IN-SLICE"]
    );
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-22T00:00:00Z"));
    assert!(stopped(&messages), "{messages:?}");

    let next = run_fetch(
        &api,
        &request_after("2026-10-22T00:00:00Z", &request.state_dir)?,
    )?;
    assert_eq!(
        api.argument(1, "startTime"),
        Some(json!("2026-10-21T00:00:00"))
    );
    assert_eq!(
        api.argument(1, "endTime"),
        Some(json!("2027-11-30T18:00:00"))
    );
    assert_eq!(
        pointers(&records(&next)),
        [
            "gcal:team@example.com/EVENT-AFTER-SLICE",
            "gcal:team@example.com/EVENT-LATER"
        ]
    );
    assert_eq!(cursor(&next).as_deref(), Some("2026-10-25T18:00:00Z"));
    assert!(!stopped(&next), "{next:?}");
    Ok(())
}

#[test]
fn a_new_event_is_recorded() -> Result<()> {
    let (state_dir, first_cursor, _) = first_fetch(vec![meeting()])?;

    let api = api(vec![vec![meeting(), upcoming()]]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;

    assert_eq!(
        pointers(&records(&messages)),
        ["gcal:team@example.com/EVENT-LATER"]
    );
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));
    Ok(())
}

#[test]
fn an_unchanged_event_is_not_recorded() -> Result<()> {
    let (state_dir, first_cursor, first) = first_fetch(vec![meeting(), upcoming()])?;
    assert_eq!(first.len(), 2);

    let api = api(vec![vec![meeting(), upcoming()]]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;

    assert!(records(&messages).is_empty(), "{messages:?}");
    assert!(warnings(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));
    Ok(())
}

/// An event Google lists with a new `updated` is recorded as it now is, wherever it now starts,
/// and not again by the next fetch, which lists it unchanged.
#[test]
fn a_changed_event_is_recorded_once() -> Result<()> {
    let (state_dir, first_cursor, _) = first_fetch(vec![upcoming()])?;
    let moved = with(
        edited(upcoming(), "2026-10-25T17:30:00Z"),
        "start",
        json!({"dateTime": "2026-11-03T09:00:00Z"}),
    );

    let api = api(vec![vec![moved.clone()], vec![moved]]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;
    let recorded = records(&messages);
    assert_eq!(pointers(&recorded), ["gcal:team@example.com/EVENT-LATER"]);
    assert_eq!(starts(&recorded), ["2026-11-03T09:00:00Z"]);
    assert_eq!(
        recorded.first().and_then(|record| record.title.as_deref()),
        Some("Weekly sync, new room")
    );

    let next_cursor = cursor(&messages).context("the fetch moved on")?;
    let mut next = request_after(&next_cursor, &state_dir)?;
    next.window_end = at("2026-10-25T18:15:00Z")?;
    let again = run_fetch(&api, &next)?;
    assert!(records(&again).is_empty(), "{again:?}");
    Ok(())
}

/// The list an earlier build kept names each event by its start alone, without Google's
/// `updated`. That build recorded every change up to its cursor's time, so the first fetch
/// records an event it holds only when the event changed after that time, and keeps the version
/// of every event it lists, so the next fetch records neither.
#[test]
fn an_entry_an_earlier_build_wrote_is_recorded_only_when_the_event_changed_after_its_cursor(
) -> Result<()> {
    const STORED: &str = "sync-2@2026-10-25T12:00:00Z";
    let request = request(Some(STORED))?;
    std::fs::write(
        request.state_dir.join(EMITTED_FILE),
        json!({"calendars": {"team@example.com": {
            "stored": {"EVENT-LATER": "2026-11-02T09:00:00Z"},
            "proposed": {"cursor": STORED, "recorded": {
                "EVENT-LATER": "2026-11-02T09:00:00Z",
                "EVENT-CHANGED": "2026-11-03T09:00:00Z"
            }}
        }}})
        .to_string(),
    )?;
    let before = with(upcoming(), "updated", json!("2026-10-25T11:59:59Z"));
    let after = edited(
        event(
            "EVENT-CHANGED",
            "2026-11-03T09:00:00Z",
            "2026-11-03T10:00:00Z",
            None,
        ),
        "2026-10-25T12:00:01Z",
    );
    let api = api(vec![
        vec![before.clone(), after.clone()],
        vec![before, after],
    ]);
    let messages = run_fetch(&api, &request)?;

    assert!(warnings(&messages).is_empty(), "{messages:?}");
    assert_eq!(
        pointers(&records(&messages)),
        ["gcal:team@example.com/EVENT-CHANGED"]
    );

    let next = cursor(&messages).context("the fetch moved on")?;
    let again = run_fetch(&api, &request_after(&next, &request.state_dir)?)?;
    assert!(records(&again).is_empty(), "{again:?}");
    Ok(())
}

/// An event the list holds that starts in the span the listing covered, from the time the
/// calendar is stored through to the horizon, and that the listing no longer names was deleted:
/// it is recorded again under its pointer, at the start the list keeps, as `[event cancelled]`,
/// and leaves the list, so the next fetch records nothing of it. One that started before that
/// span, which the listing does not reach, is not.
#[test]
fn an_event_no_longer_listed_in_the_span_is_recorded_cancelled() -> Result<()> {
    let (state_dir, first_cursor, first) = first_fetch(vec![meeting(), upcoming()])?;
    assert_eq!(first.len(), 2);

    let api = api(vec![Vec::new(), Vec::new()]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;

    let recorded = records(&messages);
    assert_eq!(pointers(&recorded), ["gcal:team@example.com/EVENT-LATER"]);
    assert_eq!(starts(&recorded), ["2026-11-02T09:00:00Z"]);
    assert!(
        recorded
            .iter()
            .all(|record| record.text == "[event cancelled]" && record.context),
        "{recorded:?}"
    );
    assert_eq!(
        recorded.first().map(|record| &record.raw),
        Some(&json!({"id": "EVENT-LATER", "status": "cancelled"}))
    );
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));

    let next = cursor(&messages).context("the fetch moved on")?;
    let again = run_fetch(&api, &request_after(&next, &state_dir)?)?;
    assert!(records(&again).is_empty(), "{again:?}");
    Ok(())
}

/// An event the listing names cancelled is recorded as cancelled, at the start the list keeps,
/// when the list holds it; one no fetch recorded produces nothing.
#[test]
fn an_event_listed_cancelled_is_recorded_cancelled_once_recorded() -> Result<()> {
    let (state_dir, first_cursor, first) = first_fetch(vec![meeting()])?;
    assert_eq!(starts(&first), ["2026-10-25T09:00:00Z"]);

    let api = api(vec![vec![
        json!({"id": "EVENT-EXAMPLE", "status": "cancelled"}),
        event(
            "EVENT-NEVER-STORED",
            "2026-11-02T09:00:00Z",
            "2026-11-02T10:00:00Z",
            Some("cancelled"),
        ),
    ]]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;

    let records = records(&messages);
    assert_eq!(pointers(&records), ["gcal:team@example.com/EVENT-EXAMPLE"]);
    // The record replaces the one the store holds, at the start that one has.
    assert_eq!(starts(&records), ["2026-10-25T09:00:00Z"]);
    assert!(
        records
            .iter()
            .all(|record| record.text == "[event cancelled]" && !record.context),
        "{records:?}"
    );
    assert!(warnings(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));
    Ok(())
}

/// Nothing that starts at or after the horizon, 400 days past the window end to the second, is
/// recorded, even from a reply that holds more than Google was asked for: a yearly series with
/// no end yields its next instance or two, and the list names no more. A later fetch, whose
/// horizon has moved on, records the events it reached, once.
#[test]
fn nothing_that_starts_at_or_after_the_horizon_is_recorded_until_the_horizon_reaches_it(
) -> Result<()> {
    // The horizon is 2027-11-29T18:00:00Z, and an all-day event starts at midnight UTC.
    let mut items = (2026..=2056).map(birthday).collect::<Vec<_>>();
    items.extend([
        all_day("EVENT-HORIZON-DAY", "2027-11-29", "2027-11-30"),
        all_day("EVENT-DAY-AFTER", "2027-11-30", "2027-12-01"),
        event(
            "EVENT-AT-HORIZON",
            "2027-11-29T18:00:00Z",
            "2027-11-29T19:00:00Z",
            None,
        ),
        event(
            "EVENT-JUST-BEFORE",
            "2027-11-29T17:59:59Z",
            "2027-11-29T19:00:00Z",
            None,
        ),
    ]);
    let api = api(vec![items.clone(), items]);
    let mut first = request(None)?;
    first.window_end = at("2026-10-25T18:00:00.400Z")?;
    let messages = run_fetch(&api, &first)?;

    assert_eq!(
        pointers(&records(&messages)),
        [
            "gcal:team@example.com/BIRTHDAY-EXAMPLE_20261103",
            "gcal:team@example.com/BIRTHDAY-EXAMPLE_20271103",
            "gcal:team@example.com/EVENT-HORIZON-DAY",
            "gcal:team@example.com/EVENT-JUST-BEFORE"
        ]
    );
    let list = std::fs::read_to_string(first.state_dir.join(EMITTED_FILE))?;
    assert!(list.contains("BIRTHDAY-EXAMPLE_20271103"), "{list}");
    assert!(!list.contains("BIRTHDAY-EXAMPLE_20281103"), "{list}");
    assert!(!list.contains("EVENT-AT-HORIZON"), "{list}");

    let first_cursor = cursor(&messages).context("the first fetch moved on")?;
    let mut later = request_after(&first_cursor, &first.state_dir)?;
    later.window_end = at("2026-10-26T18:00:00Z")?;
    let later_messages = run_fetch(&api, &later)?;
    assert_eq!(
        pointers(&records(&later_messages)),
        [
            "gcal:team@example.com/EVENT-DAY-AFTER",
            "gcal:team@example.com/EVENT-AT-HORIZON"
        ]
    );
    Ok(())
}

#[test]
fn a_listing_from_past_the_horizon_starts_at_the_horizon() -> Result<()> {
    // A fetch given a window end long before its cursor's time; Google refuses a listing whose
    // start is not before its end.
    let api = api(vec![Vec::new()]);
    let request = request(Some("2028-01-01T00:00:00Z"))?;
    let messages = run_fetch(&api, &request)?;

    assert!(!ended_with_error(&messages), "{messages:?}");
    assert_eq!(
        api.argument(0, "startTime"),
        Some(json!("2027-11-29T18:00:00"))
    );
    assert_eq!(
        api.argument(0, "endTime"),
        Some(json!("2027-11-30T18:00:00"))
    );
    Ok(())
}

#[test]
fn a_failure_part_way_through_a_listing_leaves_the_cursor_alone() -> Result<()> {
    // Google answered without the field the record's timestamp comes from.
    let mut malformed = upcoming();
    if let Some(fields) = malformed.as_object_mut() {
        fields.remove("start");
    }
    let api = api(vec![vec![meeting(), malformed]]);
    let request = request(Some("2026-10-24T00:00:00Z"))?;
    let messages = run_fetch(&api, &request)?;

    // The run stopped inside the listing, so it proposes no cursor and the stored one stands:
    // the next fetch lists the same span again.
    assert!(records(&messages).is_empty());
    assert_eq!(cursor(&messages), None);
    assert!(ended_with_error(&messages), "{messages:?}");
    Ok(())
}

#[test]
fn an_event_that_started_more_than_the_horizon_ago_is_forgotten() -> Result<()> {
    let old = event(
        "EVENT-OLD",
        "2025-10-01T09:00:00Z",
        "2025-10-01T10:00:00Z",
        None,
    );
    // The reply holds more than Google was asked for, so the first fetch records both.
    let (state_dir, first_cursor, first) = first_fetch(vec![old, meeting()])?;
    assert_eq!(first.len(), 2);
    let list = std::fs::read_to_string(state_dir.join(EMITTED_FILE))?;
    assert!(list.contains("EVENT-OLD"), "{list}");

    // 400 days before this window's end is 2025-10-26T18:00:00Z, after the old event started.
    let api = api(vec![vec![
        json!({"id": "EVENT-OLD", "status": "cancelled"}),
        meeting(),
    ]]);
    let mut later = request_after(&first_cursor, &state_dir)?;
    later.window_end = at("2026-11-30T18:00:00Z")?;
    let messages = run_fetch(&api, &later)?;

    assert!(records(&messages).is_empty(), "{messages:?}");
    let list = std::fs::read_to_string(state_dir.join(EMITTED_FILE))?;
    let saved: Value = serde_json::from_str(&list)?;
    let proposed = saved
        .pointer("/calendars/team@example.com/proposed/recorded")
        .context("the fetch saved its entries")?;
    assert!(proposed.get("EVENT-OLD").is_none(), "{list}");
    assert!(proposed.get("EVENT-EXAMPLE").is_some(), "{list}");
    Ok(())
}

#[test]
fn a_corrupt_list_of_emitted_events_records_every_listed_event_again_with_a_warning() -> Result<()>
{
    let (state_dir, first_cursor, _) = first_fetch(vec![upcoming()])?;
    std::fs::write(state_dir.join("emitted.json"), b"{not json")?;

    let api = api(vec![vec![upcoming()]]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &state_dir)?)?;

    assert_eq!(
        pointers(&records(&messages)),
        ["gcal:team@example.com/EVENT-LATER"]
    );
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("emitted.json")),
        "{messages:?}"
    );
    assert!(!ended_with_error(&messages), "{messages:?}");
    assert_eq!(cursor(&messages).as_deref(), Some("2026-10-25T18:00:00Z"));
    let list = std::fs::read_to_string(state_dir.join("emitted.json"))?;
    assert!(list.contains("EVENT-LATER"), "{list}");
    Ok(())
}

#[test]
fn a_calendar_with_a_cursor_and_no_list_of_emitted_events_warns_once() -> Result<()> {
    // An earlier build kept no list, so a calendar with a cursor has records it does not know.
    let first_api = api(vec![vec![upcoming()]]);
    let first = request(Some("sync-2@2026-10-25T12:00:00Z"))?;
    let first_messages = run_fetch(&first_api, &first)?;
    assert!(
        warnings(&first_messages)
            .iter()
            .any(|warning| warning.contains("emitted.json")),
        "{first_messages:?}"
    );
    assert!(!ended_with_error(&first_messages), "{first_messages:?}");
    let first_cursor = cursor(&first_messages).context("the first fetch moved on")?;

    let second_api = api(vec![vec![upcoming()]]);
    let messages = run_fetch(
        &second_api,
        &request_after(&first_cursor, &first.state_dir)?,
    )?;
    assert!(warnings(&messages).is_empty(), "{messages:?}");
    assert!(records(&messages).is_empty(), "{messages:?}");
    Ok(())
}

/// A fetch saves its entries before its window is stored. A window that is never stored leaves
/// the cursor where it was, and the fetch from that cursor cannot tell which version of an event
/// the store holds: it records again an event the lost window recorded changed, and one the lost
/// window recorded first, though Google changed it long before the cursor's time, as an event
/// that comes within the horizon is. Control: the fetch from the cursor the lost window proposed,
/// as once it is stored, records neither.
#[test]
fn an_event_a_window_that_was_not_stored_recorded_is_recorded_again() -> Result<()> {
    for stored in [false, true] {
        let (state_dir, stored_cursor, _) = first_fetch(vec![upcoming()])?;
        let changed = edited(upcoming(), "2026-10-25T17:30:00Z");
        // Past the first fetch's horizon, 2027-11-29T18:00:00Z, and inside the lost fetch's, a
        // quarter of an hour on.
        let reached = with(
            event(
                "EVENT-REACHED",
                "2027-11-29T18:10:00Z",
                "2027-11-29T19:00:00Z",
                None,
            ),
            "updated",
            json!("2026-01-05T10:00:00Z"),
        );
        let listed = vec![changed, reached];

        let mut lost = request_after(&stored_cursor, &state_dir)?;
        lost.window_end = at("2026-10-25T18:15:00Z")?;
        let lost_messages = run_fetch(&api(vec![listed.clone()]), &lost)?;
        assert_eq!(records(&lost_messages).len(), 2, "stored {stored}");
        let proposed = cursor(&lost_messages).context("the lost fetch moved on")?;

        let from = if stored { &proposed } else { &stored_cursor };
        let mut next = request_after(from, &state_dir)?;
        next.window_end = at("2026-10-25T18:30:00Z")?;
        let messages = run_fetch(&api(vec![listed]), &next)?;
        let recorded = records(&messages);
        if stored {
            assert!(recorded.is_empty(), "{recorded:?}");
        } else {
            assert_eq!(
                pointers(&recorded),
                [
                    "gcal:team@example.com/EVENT-LATER",
                    "gcal:team@example.com/EVENT-REACHED"
                ]
            );
            assert_eq!(
                recorded.first().and_then(|record| record.title.as_deref()),
                Some("Weekly sync, new room")
            );
        }
    }
    Ok(())
}

#[test]
fn a_cancellation_after_a_window_that_was_not_stored_reaches_the_record_the_tree_holds(
) -> Result<()> {
    let (state_dir, stored_cursor, first) = first_fetch(vec![upcoming()])?;
    assert_eq!(starts(&first), ["2026-11-02T09:00:00Z"]);

    // A fetch finds the event gone and records its cancellation, and its window is never
    // stored: the store keeps the event, and the cursor stays where it was.
    let mut lost = request_after(&stored_cursor, &state_dir)?;
    lost.window_end = at("2026-10-25T18:15:00Z")?;
    let lost_messages = run_fetch(&api(vec![Vec::new()]), &lost)?;
    assert_eq!(records(&lost_messages).len(), 1);

    // The fetch that lists from the same cursor again records the cancellation again.
    let mut again = request_after(&stored_cursor, &state_dir)?;
    again.window_end = at("2026-10-25T18:30:00Z")?;
    let messages = run_fetch(&api(vec![Vec::new()]), &again)?;

    let records = records(&messages);
    assert_eq!(pointers(&records), ["gcal:team@example.com/EVENT-LATER"]);
    assert_eq!(starts(&records), ["2026-11-02T09:00:00Z"]);
    assert!(
        records
            .iter()
            .all(|record| record.text == "[event cancelled]"),
        "{records:?}"
    );
    Ok(())
}

#[test]
fn a_cancellation_after_a_window_stored_without_moving_its_cursor_reaches_the_record() -> Result<()>
{
    let (state_dir, stored_cursor, _) = first_fetch(vec![meeting()])?;

    // A fetch given an older window end records a new meeting. Its window is stored, but the
    // cursor stays where it was, since a newer window moved it.
    let new = event(
        "EVENT-NEW",
        "2026-11-02T09:00:00Z",
        "2026-11-02T10:00:00Z",
        None,
    );
    let older_api = api(vec![vec![meeting(), new]]);
    let mut older = request_after(&stored_cursor, &state_dir)?;
    older.window_end = at("2026-10-23T18:00:00Z")?;
    let stored = run_fetch(&older_api, &older)?;
    assert_eq!(records(&stored).len(), 1);

    // The next fetch, from the cursor that did not move, finds it gone. Whether that window was
    // stored cannot be told, so the cancellation is recorded.
    let api = api(vec![vec![meeting()]]);
    let messages = run_fetch(&api, &request_after(&stored_cursor, &state_dir)?)?;

    let records = records(&messages);
    assert_eq!(pointers(&records), ["gcal:team@example.com/EVENT-NEW"]);
    assert_eq!(starts(&records), ["2026-11-02T09:00:00Z"]);
    assert!(
        records
            .iter()
            .all(|record| record.text == "[event cancelled]"),
        "{records:?}"
    );
    Ok(())
}

#[test]
fn an_event_stored_before_it_was_excluded_stays_listed() -> Result<()> {
    let (state_dir, stored_cursor, first) = first_fetch(vec![upcoming()])?;
    assert_eq!(first.len(), 1);

    // The deployment then excludes the meeting; the record the tree holds stays.
    let quiet_api = api(vec![vec![upcoming()]]);
    let mut excluded = request_after(&stored_cursor, &state_dir)?;
    excluded.exclude = vec!["gcal:team@example.com/EVENT-LATER".to_owned()];
    let quiet = run_fetch(&quiet_api, &excluded)?;
    let quiet_cursor = cursor(&quiet).context("the excluding fetch moved on")?;

    // The exclusion is lifted, and the meeting is deleted.
    let api = api(vec![Vec::new()]);
    let messages = run_fetch(&api, &request_after(&quiet_cursor, &state_dir)?)?;

    let records = records(&messages);
    assert_eq!(pointers(&records), ["gcal:team@example.com/EVENT-LATER"]);
    assert!(
        records
            .iter()
            .all(|record| record.text == "[event cancelled]"),
        "{records:?}"
    );
    Ok(())
}

#[test]
fn an_event_stored_before_it_was_excluded_stays_listed_when_it_moves_while_excluded() -> Result<()>
{
    let (state_dir, stored_cursor, _) = first_fetch(vec![upcoming()])?;

    // While excluded, the meeting moves a week on; the fetch drops that record, so the tree
    // still holds the meeting as first stored. The pattern names the calendar's events, not the
    // whole calendar, which would leave the calendar unread.
    let moved = with(
        edited(upcoming(), "2026-10-25T17:30:00Z"),
        "start",
        json!({"dateTime": "2026-11-09T09:00:00Z"}),
    );
    let moved_api = api(vec![vec![moved]]);
    let mut excluded = request_after(&stored_cursor, &state_dir)?;
    excluded.exclude = vec!["gcal:team@example.com/EVENT-*".to_owned()];
    let moved_messages = run_fetch(&moved_api, &excluded)?;
    let moved_cursor = cursor(&moved_messages).context("the excluding fetch moved on")?;

    let api = api(vec![Vec::new()]);
    let messages = run_fetch(&api, &request_after(&moved_cursor, &state_dir)?)?;

    let records = records(&messages);
    assert_eq!(pointers(&records), ["gcal:team@example.com/EVENT-LATER"]);
    assert_eq!(starts(&records), ["2026-11-02T09:00:00Z"]);
    Ok(())
}

#[test]
fn an_excluded_event_is_not_listed_as_recorded() -> Result<()> {
    // The fetch drops the record of an event the deployment excludes, so the tree never holds
    // it.
    let first_api = api(vec![vec![upcoming()]]);
    let mut first = request(None)?;
    first.exclude = vec!["gcal:team@example.com/EVENT-LATER".to_owned()];
    let first_messages = run_fetch(&first_api, &first)?;
    let first_cursor = cursor(&first_messages).context("the first fetch moved on")?;
    let list = std::fs::read_to_string(first.state_dir.join("emitted.json"))?;
    assert!(!list.contains("EVENT-LATER"), "{list}");

    let api = api(vec![Vec::new()]);
    let messages = run_fetch(&api, &request_after(&first_cursor, &first.state_dir)?)?;

    assert!(records(&messages).is_empty(), "{messages:?}");
    Ok(())
}

/// An event whose text names an excluded key, an issue in its description or a link in its
/// title, is not stored, from a first fetch or from a cursor, and the list of recorded events does
/// not name it, only its withheld events do, so its later cancellation records nothing either. An
/// event that names another key is kept. Control: with no key configured, all three are stored
/// and listed.
#[test]
fn an_event_that_names_an_excluded_key_is_not_stored_or_listed() -> Result<()> {
    let described = with(
        event(
            "EVENT-DESCRIBED",
            "2026-10-25T09:00:00Z",
            "2026-10-25T10:00:00Z",
            None,
        ),
        "description",
        json!("Agenda: SYNTH-12, then INFRA-4."),
    );
    let titled = with(
        event(
            "EVENT-TITLED",
            "2026-10-25T11:00:00Z",
            "2026-10-25T12:00:00Z",
            None,
        ),
        "summary",
        json!("Review dispatch://SYNTH/artifact/plan"),
    );
    let other = with(
        event(
            "EVENT-OTHER",
            "2026-10-25T13:00:00Z",
            "2026-10-25T14:00:00Z",
            None,
        ),
        "description",
        json!("Agenda: SYNTHB-12."),
    );
    let items = vec![described, titled, other];
    for start in [Some("2026-10-24T18:00:00Z"), None] {
        for excluded in [true, false] {
            let fake = api(vec![items.clone()]);
            let mut request = request(start)?;
            request.config = if excluded {
                json!({"calendars": ["team@example.com"], "exclude_keys": ["SYNTH"]})
            } else {
                json!({"calendars": ["team@example.com"]})
            };
            let messages = run_fetch(&fake, &request)?;
            let mut stored = records(&messages)
                .into_iter()
                .map(|record| record.pointer)
                .collect::<Vec<_>>();
            stored.sort();
            let emitted: Value = serde_json::from_str(&std::fs::read_to_string(
                request.state_dir.join("emitted.json"),
            )?)?;
            let list = emitted
                .pointer("/calendars/team@example.com/proposed/recorded")
                .map(Value::to_string)
                .unwrap_or_default();
            let case = format!("cursor {start:?}, excluded {excluded}");
            if excluded {
                assert_eq!(stored, ["gcal:team@example.com/EVENT-OTHER"], "{case}");
                assert!(!list.contains("EVENT-DESCRIBED"), "{case}: {list}");
                assert!(!list.contains("EVENT-TITLED"), "{case}: {list}");
            } else {
                assert_eq!(stored.len(), 3, "{case}: {stored:?}");
                assert!(list.contains("EVENT-DESCRIBED"), "{case}: {list}");
            }
            assert!(list.contains("EVENT-OTHER"), "{case}: {list}");
            assert_eq!(
                emitted
                    .pointer("/calendars/team@example.com/withheld/EVENT-DESCRIBED")
                    .is_some(),
                excluded,
                "{case}: {emitted}"
            );
            let next = cursor(&messages).context("the fetch moved on")?;
            let cancelled = json!({"id": "EVENT-DESCRIBED", "status": "cancelled"});
            let later = api(vec![vec![cancelled]]);
            let mut after = request_after(&next, &request.state_dir)?;
            after.config = request.config.clone();
            let cancellations = records(&run_fetch(&later, &after)?);
            assert_eq!(
                cancellations.is_empty(),
                excluded,
                "{case}: {cancellations:?}"
            );
        }
    }
    Ok(())
}

/// A calendar the deployment excludes whole — every pointer of it named by a pattern,
/// `gcal:<calendar>/*`, or its id, an address, named by `exclude_emails` — is neither
/// planned nor read, though the request carries its cursor: no hello names it, no stream
/// ends for it, no warning names it and no request asks for its events. Its id is an
/// address, which a window must not name. Control: with neither, it is planned, read and
/// ended.
#[test]
fn a_calendar_a_pattern_excludes_whole_is_neither_planned_nor_read() -> Result<()> {
    const EXCLUDED: &str = "falcon@partner.example";
    for how in ["none", "pattern", "address"] {
        let patterned = how != "none";
        let fake = api(vec![vec![meeting()], vec![meeting()]]);
        let mut request = request(Some("2026-10-24T18:00:00Z"))?;
        request.config = if how == "address" {
            json!({"calendars": ["team@example.com", EXCLUDED],
                "exclude_emails": ["Falcon@Partner.example"]})
        } else {
            json!({"calendars": ["team@example.com", EXCLUDED]})
        };
        request
            .cursors
            .insert(EXCLUDED.to_owned(), "2026-10-24T18:00:00Z".to_owned());
        if how == "pattern" {
            request.exclude = vec![format!("gcal:{EXCLUDED}/*")];
        }
        let mut config = parse_config(&request.config)?;
        config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
        let mut messages = Vec::new();
        let mut sink = |message| {
            messages.push(message);
            Ok(())
        };
        emit_fetch_hello(&request, &config, &mut sink)?;
        fetch_with_api(&request, &config, &fake, &mut sink)?;
        let naming = messages
            .iter()
            .filter(|message| format!("{message:?}").contains(EXCLUDED))
            .count();
        let asked = fake.asked();
        let asked_excluded = asked
            .iter()
            .filter(|calendar| *calendar == EXCLUDED)
            .count();
        if patterned {
            assert_eq!(naming, 0, "{how}: {messages:?}");
            assert_eq!(asked_excluded, 0, "{how}: {asked:?}");
        } else {
            assert!(naming > 0, "{messages:?}");
            assert!(asked_excluded > 0, "{asked:?}");
        }
        assert!(
            asked.iter().any(|calendar| calendar == "team@example.com"),
            "{how}: {asked:?}"
        );
    }
    Ok(())
}

/// A list of recorded events this build cannot read is dropped with a warning in the
/// source's own words: the reader's, which can quote the list's calendars and events, only
/// the warning's detail, for the job log, carries.
#[test]
fn an_unreadable_list_of_recorded_events_is_explained_in_the_job_log_alone() -> Result<()> {
    let dir = scratch()?;
    std::fs::write(dir.0.join(EMITTED_FILE), "falcon@partner.example: not json")?;
    let (list, warning) = Emitted::load(&dir.0);
    assert!(list.calendars.is_empty());
    let warning = warning.context("an unreadable list warns")?;
    assert!(warning.message.contains(EMITTED_FILE), "{warning:?}");
    assert!(!warning.message.contains("line 1"), "{warning:?}");
    assert!(
        warning
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("line 1")),
        "{warning:?}"
    );
    Ok(())
}

/// An event a window stored before it named an excluded key is taken off the list of
/// recorded events once a change names one: the change is not stored, and nor is its later
/// cancellation. Control: a change that names no key is stored and keeps the event listed, so
/// its cancellation is recorded.
#[test]
fn an_event_that_comes_to_name_an_excluded_key_is_forgotten() -> Result<()> {
    for (agenda, withheld) in [("Agenda: SYNTH-12", true), ("Agenda: INFRA-4", false)] {
        let config = json!({"calendars": ["team@example.com"], "exclude_keys": ["SYNTH"]});
        let ordinary = upcoming();
        let updated = with(
            with(ordinary.clone(), "description", json!(agenda)),
            "updated",
            json!("2026-10-25T17:30:00Z"),
        );
        let cancelled = json!({"id": "EVENT-LATER", "status": "cancelled"});

        let mut first = request(Some("2026-10-24T18:00:00Z"))?;
        first.config = config.clone();
        let stored = run_fetch(&api(vec![vec![ordinary]]), &first)?;
        assert_eq!(
            records(&stored).len(),
            1,
            "{agenda}: the ordinary event is stored"
        );

        let mut second = request_after(
            &cursor(&stored).context("the first fetch moved on")?,
            &first.state_dir,
        )?;
        second.config = config.clone();
        second.window_end = at("2026-10-25T18:15:00Z")?;
        let update = run_fetch(&api(vec![vec![updated]]), &second)?;
        let list = std::fs::read_to_string(first.state_dir.join("emitted.json"))?;
        assert_eq!(records(&update).is_empty(), withheld, "{agenda}");

        let mut third = request_after(
            &cursor(&update).context("the second fetch moved on")?,
            &first.state_dir,
        )?;
        third.config = config;
        third.window_end = at("2026-10-25T18:30:00Z")?;
        let cancellation = run_fetch(&api(vec![vec![cancelled]]), &third)?;
        assert_eq!(
            records(&cancellation).is_empty(),
            withheld,
            "{agenda}: {list}"
        );
    }
    Ok(())
}

/// An event the content net withholds is judged and logged once: the next fetch, which lists it
/// unchanged, neither stores nor logs it, and a fetch that lists it changed judges it again, and
/// withholds and logs it again. An event the deployment's patterns exclude is never rendered:
/// the source emits no record of it, and logs nothing of one that names the key.
#[test]
fn a_withheld_event_is_logged_once_until_it_changes_and_an_excluded_one_is_never_rendered(
) -> Result<()> {
    const LOGGED: &str = r#"{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"gcal:team@example.com/EVENT-LATER"}"#;
    let config = json!({"calendars": ["team@example.com"], "exclude_keys": ["SYNTH"]});
    let exclude = vec!["gcal:team@example.com/EVENT-EXCLUDED*".to_owned()];
    let secret = with(upcoming(), "description", json!("Agenda: SYNTH-12"));
    let excluded = [
        with(upcoming(), "id", json!("EVENT-EXCLUDED")),
        with(secret.clone(), "id", json!("EVENT-EXCLUDED-SECRET")),
    ];
    let listing = |secret: &Value| {
        let mut events = vec![secret.clone()];
        events.extend(excluded.iter().cloned());
        events
    };
    let changed = edited(secret.clone(), "2026-10-25T18:20:00Z");

    let mut first = request(Some("2026-10-24T18:00:00Z"))?;
    first.config = config.clone();
    first.exclude.clone_from(&exclude);
    let mut cursor_after = None::<String>;
    for (window_end, listed, logged) in [
        ("2026-10-25T18:00:00Z", &secret, vec![LOGGED]),
        ("2026-10-25T18:15:00Z", &secret, Vec::new()),
        ("2026-10-25T18:30:00Z", &changed, vec![LOGGED]),
    ] {
        let mut fetch = match &cursor_after {
            Some(cursor) => request_after(cursor, &first.state_dir)?,
            None => first.request.clone(),
        };
        fetch.config = config.clone();
        fetch.exclude.clone_from(&exclude);
        fetch.window_end = at(window_end)?;
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api(vec![listing(listed)]), &fetch)?;
        assert_eq!(
            crate::source::content_net::tests::take_logged(),
            logged,
            "{window_end}"
        );
        assert_eq!(
            pointers(&records(&messages)),
            Vec::<String>::new(),
            "{window_end}"
        );
        cursor_after = Some(cursor(&messages).context("the fetch moved on")?);
    }
    Ok(())
}

/// An event an excluded address organizes, created or attends is not stored, though it names
/// no key, and nor is one whose HTML description splits a key with markup; each drop is
/// logged by pointer alone. An event only public addresses take part in is kept. Control:
/// with no key or address configured, all five are stored and nothing is logged.
#[test]
fn an_event_an_excluded_address_takes_part_in_is_not_stored() -> Result<()> {
    let with_field = |id: &str, field: &str, value: Value| {
        with(
            event(id, "2026-10-25T09:00:00Z", "2026-10-25T10:00:00Z", None),
            field,
            value,
        )
    };
    let items = vec![
        with_field(
            "EVENT-ORGANIZED",
            "organizer",
            json!({"email": "Outside@Partner.example"}),
        ),
        with_field(
            "EVENT-CREATED",
            "creator",
            json!({"email": "outside@partner.example"}),
        ),
        with_field(
            "EVENT-ATTENDED",
            "attendees",
            json!([{"email": "ada@example.org"}, {"email": "outside@partner.example"}]),
        ),
        with_field(
            "EVENT-HTML",
            "description",
            json!("<p>Review <b>SYNTH</b>-12</p>"),
        ),
        with_field(
            "EVENT-PUBLIC",
            "attendees",
            json!([{"email": "ada@example.org"}]),
        ),
    ];
    for excluded in [true, false] {
        let fake = api(vec![items.clone()]);
        let mut request = request(Some("2026-10-24T18:00:00Z"))?;
        request.config = if excluded {
            json!({
                "calendars": ["team@example.com"],
                "exclude_keys": ["SYNTH"],
                "exclude_emails": ["outside@partner.example"]
            })
        } else {
            json!({"calendars": ["team@example.com"]})
        };
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&fake, &request)?;
        let logged = crate::source::content_net::tests::take_logged();
        let mut stored = records(&messages)
            .into_iter()
            .map(|record| record.pointer)
            .collect::<Vec<_>>();
        stored.sort();
        if excluded {
            assert_eq!(stored, ["gcal:team@example.com/EVENT-PUBLIC"]);
            assert_eq!(
                logged,
                [
                    r#"{"event":"withheld","reason":"private-address","pointer":"gcal:team@example.com/EVENT-ORGANIZED"}"#,
                    r#"{"event":"withheld","reason":"private-address","pointer":"gcal:team@example.com/EVENT-CREATED"}"#,
                    r#"{"event":"withheld","reason":"private-address","pointer":"gcal:team@example.com/EVENT-ATTENDED"}"#,
                    r#"{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"gcal:team@example.com/EVENT-HTML"}"#,
                ]
            );
        } else {
            assert_eq!(stored.len(), 5, "{stored:?}");
            assert!(logged.is_empty(), "{logged:?}");
        }
    }
    Ok(())
}

/// An event that names a private repository as `owner/name` or the project's name, and no
/// key, is not stored, and its drop is logged without the term. A public repository and a
/// public phrase are kept. Control: with no term configured, all four are stored.
#[test]
fn an_event_that_names_a_repository_or_the_projects_name_is_not_stored() -> Result<()> {
    let described = |id: &str, description: &str| {
        with(
            event(id, "2026-10-25T09:00:00Z", "2026-10-25T10:00:00Z", None),
            "description",
            json!(description),
        )
    };
    let items = vec![
        described(
            "EVENT-REPO",
            "Walk through github.com/example-org/synth/pull/3",
        ),
        described("EVENT-NAME", "Project  Falcon weekly"),
        described("EVENT-PUBLIC-REPO", "Walk through example-org/public-repo"),
        described("EVENT-PUBLIC", "Quarterly plan"),
    ];
    for excluded in [true, false] {
        let fake = api(vec![items.clone()]);
        let mut request = request(Some("2026-10-24T18:00:00Z"))?;
        request.config = if excluded {
            json!({
                "calendars": ["team@example.com"],
                "exclude_repositories": ["example-org/synth"],
                "exclude_terms": ["Project Falcon"]
            })
        } else {
            json!({"calendars": ["team@example.com"]})
        };
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&fake, &request)?;
        let logged = crate::source::content_net::tests::take_logged();
        let mut stored = records(&messages)
            .into_iter()
            .map(|record| record.pointer)
            .collect::<Vec<_>>();
        stored.sort();
        if excluded {
            assert_eq!(
                stored,
                [
                    "gcal:team@example.com/EVENT-PUBLIC",
                    "gcal:team@example.com/EVENT-PUBLIC-REPO"
                ]
            );
            assert_eq!(
                logged,
                [
                    r#"{"event":"withheld","reason":"private-term","pointer":"gcal:team@example.com/EVENT-REPO"}"#,
                    r#"{"event":"withheld","reason":"private-term","pointer":"gcal:team@example.com/EVENT-NAME"}"#,
                ]
            );
        } else {
            assert_eq!(stored.len(), 4, "{stored:?}");
        }
    }
    Ok(())
}

/// An event whose HTML description splits a key or a phrase over a block or line-break tag
/// is not stored: the tag reads as a line break, an inline tag as nothing. Control: the same
/// descriptions naming another key or phrase are stored.
#[test]
fn an_event_whose_html_blocks_name_a_key_or_phrase_is_not_stored() -> Result<()> {
    let described = |id: &str, description: String| {
        with(
            event(id, "2026-10-25T09:00:00Z", "2026-10-25T10:00:00Z", None),
            "description",
            json!(description),
        )
    };
    for (key, phrase, withheld) in [("SYNTH", "Falcon", true), ("SYNTHB", "Falconer", false)] {
        let items = vec![
            described("EVENT-P", format!("<p>Notes</p><p><b>{key}</b>-12</p>")),
            described("EVENT-BR", format!("Notes<br><b>{key}</b>-12")),
            described("EVENT-PHRASE", format!("Project<br>{phrase} weekly")),
            described(
                "EVENT-SECTION",
                format!("<section>Notes</section><section><b>{key}</b>-12</section>"),
            ),
            described(
                "EVENT-ARTICLE",
                format!("<article>Project</article><article>{phrase} weekly</article>"),
            ),
        ];
        let fake = api(vec![items]);
        let mut request = request(Some("2026-10-24T18:00:00Z"))?;
        request.config = json!({
            "calendars": ["team@example.com"],
            "exclude_keys": ["SYNTH"],
            "exclude_terms": ["Project Falcon"]
        });
        let stored = records(&run_fetch(&fake, &request)?);
        assert_eq!(
            stored.len(),
            if withheld { 0 } else { 5 },
            "{key}: {stored:?}"
        );
    }
    Ok(())
}

#[test]
fn a_list_of_emitted_events_that_cannot_be_saved_leaves_the_cursor_alone() -> Result<()> {
    let mut request = request(Some("2026-10-25T12:00:00Z"))?;
    // The state directory is a file, so nothing can be saved under it.
    let blocked = request.state_dir.join("blocked");
    std::fs::write(&blocked, b"")?;
    request.state_dir = blocked;
    let api = api(vec![vec![upcoming()]]);
    let messages = run_fetch(&api, &request)?;

    // Stored without its entry in the list, the meeting's removal would later be lost, so the
    // stream stores nothing and the next fetch lists the same span again.
    assert!(records(&messages).is_empty(), "{messages:?}");
    assert_eq!(cursor(&messages), None);
    assert!(ended_with_error(&messages), "{messages:?}");
    Ok(())
}
