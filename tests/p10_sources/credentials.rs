//! Google credentials and the checks that span Google sources: the calendar source, the cursors
//! a whole Google fetch saves, a refreshed credential and one read from Secret Manager.

use anyhow::{Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat};
use ctx_memory::source;
use serde_json::{json, Value};

use crate::fixtures::{fetch_request, remove_scratch, run_conformance, scratch, source_spec};
use crate::support::fake_google::{
    clear_google_environment, FakeGoogle, McpReply, McpRoute, ACCESS_TOKEN,
};
use crate::support::fake_http::FakeHttp;

/// The `list_events` route that answers every listing with `events`.
pub(super) fn calendar_listing(events: &Value) -> McpRoute {
    McpRoute::new(
        "calendar",
        "list_events",
        McpReply::Structured(json!({ "events": events })),
    )
}

#[test]
fn calendar_fetch_calls_the_configured_calendar_id() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("calendar-id")?;
    let server = FakeGoogle::start_mcp(vec![calendar_listing(&json!([{
        "id": "EVENT-EXAMPLE",
        "summary": "Weekly sync",
        "updated": "2026-10-25T17:00:00Z",
        "start": {"dateTime": "2026-10-25T09:00:00Z"},
        "end": {"dateTime": "2026-10-25T10:00:00Z"},
        "attendees": [{"email": "alice@example.com", "responseStatus": "accepted"}]
    }]))
    .when(|arguments| arguments.get("calendarId") == Some(&json!("team@example.com")))])?;
    server.use_in_environment("ya29.calendar-test");

    let spec = source_spec("calendar", "calendars = [\"team@example.com\"]\n")?;
    let request = fetch_request(
        &root,
        "calendar",
        "gcal",
        json!({ "calendars": ["team@example.com"] }),
    )?;
    let source = source::open(&spec, "gcal")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let calls = server.mcp_calls()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert_eq!(
        calls
            .iter()
            .map(|call| (call.tool.as_str(), call.arguments.get("calendarId")))
            .collect::<Vec<_>>(),
        [("list_events", Some(&json!("team@example.com")))]
    );
    let record = outcome
        .records
        .first()
        .context("the fetch stored a record")?;
    assert_eq!(record.pointer, "gcal:team@example.com/EVENT-EXAMPLE");
    assert!(record.text.contains("alice@example.com"), "{}", record.text);
    let cursor = outcome
        .streams
        .get("team@example.com")
        .and_then(|stream| stream.cursor.clone())
        .context("the calendar stream proposed a cursor")?;
    // The cursor names the time the calendar is stored through, the window end, which the next
    // fetch lists from.
    assert_eq!(cursor, "2026-10-25T18:00:00Z");
    Ok(())
}

/// A listing expands a yearly series with no end into decades of instances. Through the real
/// HTTP client, the fetch asks Google's Calendar MCP server for nothing past the horizon, 400
/// days past the window end, and records nothing past it even from a reply that holds more.
#[test]
fn a_calendar_fetch_records_a_yearly_series_only_up_to_its_horizon() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("calendar-horizon")?;
    let instances = (2026..=2056)
        .map(|year| {
            json!({
                "id": format!("BIRTHDAY-EXAMPLE_{year}1103"),
                "summary": "Ada Lovelace's birthday",
                "updated": "2026-01-05T10:00:00Z",
                "eventType": "BIRTHDAY",
                "recurringEventId": "BIRTHDAY-EXAMPLE",
                "start": {"date": format!("{year}-11-03")},
                "end": {"date": format!("{year}-11-04")}
            })
        })
        .collect::<Vec<_>>();
    let server = FakeGoogle::start_mcp(vec![calendar_listing(&json!(instances))])?;
    server.use_in_environment("ya29.calendar-test");

    let spec = source_spec("calendar", "calendars = [\"team@example.com\"]\n")?;
    let request = fetch_request(
        &root,
        "calendar",
        "gcal",
        json!({ "calendars": ["team@example.com"] }),
    )?;
    let source = source::open(&spec, "gcal")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let calls = server.mcp_calls()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    // A fetch makes one listing. The window ends 2026-10-25T18:00:00Z; Google is asked for a day
    // past the horizon, since it places an all-day event by the calendar's time zone.
    let ends = calls
        .iter()
        .map(|call| {
            (
                call.arguments.get("endTime"),
                call.arguments.get("timeZone"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ends,
        [(Some(&json!("2027-11-30T18:00:00")), Some(&json!("UTC")))]
    );
    let starts = outcome
        .records
        .iter()
        .map(|record| record.ts.to_rfc3339_opts(SecondsFormat::Secs, true))
        .collect::<Vec<_>>();
    assert_eq!(starts, ["2026-11-03T00:00:00Z", "2027-11-03T00:00:00Z"]);
    Ok(())
}

/// Through the `ctx` binary: a fetch stores an occurrence of a series in its slot next June; it
/// then moves to 500 days past the window end, past the horizon, so the next fetch's listing no
/// longer names it, which reads as its removal. `ctx resolve` then serves it as cancelled, at
/// the start it was stored at, until a listing reaches its new start.
#[test]
fn a_stored_occurrence_moved_past_the_horizon_resolves_as_cancelled() -> Result<()> {
    let root = scratch("calendar-moved-occurrence")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let occurrence = json!({
        "id": "EVENT-SERIES_20270614",
        "summary": "Quarterly review",
        "updated": "2026-10-01T12:00:00Z",
        "recurringEventId": "EVENT-SERIES",
        "originalStartTime": {"dateTime": "2027-06-14T08:00:00Z"},
        "start": {"dateTime": "2027-06-14T08:00:00Z"},
        "end": {"dateTime": "2027-06-14T09:00:00Z"}
    });
    // The first listing names the occurrence in its slot; the second, whose span ends at the
    // horizon, no longer names it at its new start.
    let server =
        FakeGoogle::start_mcp(vec![calendar_listing(&json!([occurrence]))
            .then(McpReply::Structured(json!({"events": []})))])?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let ctx = |arguments: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .args(["--json", "--memory", tree_text])
            .args(arguments)
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_GOOGLE_API_BASE", server.base())
            .env("CTX_CREDENTIAL_GOOGLE", "ya29.calendar-test")
            .env_remove("CTX_SERVER");
        // This test holds no lock on the environment, which another test may set an exclusion
        // variable in while this one runs.
        for variable in ctx_memory::source::EXCLUSION_VARIABLES {
            command.env_remove(variable);
        }
        command
            .output()
            .with_context(|| format!("running ctx {}", arguments.join(" ")))
    };

    let first = ctx(&["fetch", "--window-end", "2026-10-25T18:00:00Z"])?;
    let before = ctx(&["resolve", "gcal:primary/EVENT-SERIES_20270614"])?;
    let second = ctx(&["fetch", "--window-end", "2026-10-25T19:00:00Z"])?;
    let after = ctx(&["resolve", "gcal:primary/EVENT-SERIES_20270614"])?;
    let cursors = std::fs::read(root.join("data/cursors.json"));
    let calls = server.mcp_calls()?;
    remove_scratch(&root)?;

    for (name, output) in [
        ("first fetch", &first),
        ("resolve before", &before),
        ("second fetch", &second),
        ("resolve after", &after),
    ] {
        assert!(
            output.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let resolved = |output: &std::process::Output| -> Result<(String, String)> {
        let response: Value = serde_json::from_slice(&output.stdout)?;
        let field = |path: &str| {
            response
                .pointer(path)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("resolve returned {path}: {response}"))
        };
        Ok((
            field("/data/results/0/records/0/ts")?,
            field("/data/results/0/text")?,
        ))
    };
    let (start, text) = resolved(&before)?;
    assert!(text.contains("2027-06-14T08:00:00Z"), "{text}");
    assert!(!text.contains("[event cancelled]"), "{text}");
    let (cancelled_at, text) = resolved(&after)?;
    assert!(text.contains("[event cancelled]"), "{text}");
    assert_eq!(cancelled_at, start);
    assert_eq!(calls.len(), 2, "{calls:?}");
    let cursors: Value = serde_json::from_slice(&cursors?)?;
    let cursor = cursors
        .pointer("/sources/calendar/primary/cursor")
        .and_then(Value::as_str)
        .with_context(|| format!("the calendar cursor is saved: {cursors}"))?;
    assert_eq!(cursor, "2026-10-25T19:00:00Z");
    Ok(())
}

/// Through the `ctx` binary: a fetch stores a meeting; the next fetch's listing names it
/// cancelled, by its id and status alone. `ctx resolve` then serves the meeting as cancelled.
#[test]
fn a_stored_event_named_cancelled_resolves_as_cancelled() -> Result<()> {
    let root = scratch("calendar-cancelled")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let server = FakeGoogle::start_mcp(vec![calendar_listing(&json!([{
        "id": "EVENT-MEETING",
        "summary": "Planning",
        "updated": "2026-10-01T12:00:00Z",
        "start": {"dateTime": "2026-10-25T09:00:00Z"},
        "end": {"dateTime": "2026-10-25T10:00:00Z"}
    }]))
    .then(McpReply::Structured(json!({"events": [
        {"id": "EVENT-MEETING", "status": "cancelled"}
    ]})))])?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let ctx = |arguments: &[&str]| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .args(["--json", "--memory", tree_text])
            .args(arguments)
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_GOOGLE_API_BASE", server.base())
            .env("CTX_CREDENTIAL_GOOGLE", "ya29.calendar-test")
            .env_remove("CTX_SERVER");
        // This test holds no lock on the environment, which another test may set an exclusion
        // variable in while this one runs.
        for variable in ctx_memory::source::EXCLUSION_VARIABLES {
            command.env_remove(variable);
        }
        command
            .output()
            .with_context(|| format!("running ctx {}", arguments.join(" ")))
    };

    let first = ctx(&["fetch", "--window-end", "2026-10-25T18:00:00Z"])?;
    let before = ctx(&["resolve", "gcal:primary/EVENT-MEETING"])?;
    let second = ctx(&["fetch", "--window-end", "2026-10-25T19:00:00Z"])?;
    let after = ctx(&["resolve", "gcal:primary/EVENT-MEETING"])?;
    let list = std::fs::read_to_string(root.join("data/sources/calendar/emitted.json"));
    remove_scratch(&root)?;

    for (name, output) in [
        ("first fetch", &first),
        ("resolve before", &before),
        ("second fetch", &second),
        ("resolve after", &after),
    ] {
        assert!(
            output.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let text = |output: &std::process::Output| -> Result<String> {
        let response: Value = serde_json::from_slice(&output.stdout)?;
        response
            .pointer("/data/results/0/text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("resolve returned text: {response}"))
    };
    let before = text(&before)?;
    assert!(!before.contains("[event cancelled]"), "{before}");
    let after = text(&after)?;
    assert!(after.contains("[event cancelled]"), "{after}");
    // The first fetch's list of recorded events holds the meeting, and the second's, which its
    // cursor confirms once its window is stored, no longer does, so a later listing that does
    // not name it records nothing more of it.
    let list: Value = serde_json::from_str(&list?)?;
    let calendar = list
        .pointer("/calendars/primary")
        .with_context(|| format!("the list names the calendar: {list}"))?;
    assert!(
        calendar.pointer("/stored/EVENT-MEETING").is_some(),
        "{list}"
    );
    assert_eq!(
        calendar.pointer("/proposed/recorded"),
        Some(&json!({})),
        "{list}"
    );
    Ok(())
}

/// The fetch itself moves each stream's cursor; there is no separate advance command. Gmail's
/// and Drive's cursors name the time their listing reached and the items it saw in the hour
/// before, none here, and Calendar's the time alone. Every request goes to a product's MCP
/// server.
#[test]
fn a_google_fetch_saves_the_cursor_of_each_stream() -> Result<()> {
    let root = scratch("google-cursors")?;
    let tree = root.join("tree");
    let data = root.join("data");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"gmail\"\nkind = \"gmail\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new("gmail", "search_threads", McpReply::Structured(json!({}))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": []})),
        ),
        calendar_listing(&json!([])),
    ])?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;

    let fetched = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory", tree_text, "fetch"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", &data)
        .env("CTX_GOOGLE_API_BASE", server.base())
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.cursor-test")
        .output()
        .context("running the Google fetch")?;
    assert!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let cursors: Value = serde_json::from_slice(&std::fs::read(data.join("cursors.json"))?)?;
    let requests = server.requests()?;
    remove_scratch(&root)?;

    let cursor = |path: &str| {
        cursors
            .pointer(path)
            .and_then(Value::as_str)
            .with_context(|| format!("{path} is saved: {cursors}"))
    };
    for path in ["/sources/gmail/me/cursor", "/sources/drive/drive/cursor"] {
        let listed = cursor(path)?;
        let (through, seen) = listed
            .split_once(';')
            .with_context(|| format!("{listed} names the items it saw"))?;
        assert_eq!(seen, "", "{cursors}");
        DateTime::parse_from_rfc3339(through).with_context(|| format!("parsing {through}"))?;
    }
    let calendar = cursor("/sources/calendar/primary/cursor")?;
    DateTime::parse_from_rfc3339(calendar).with_context(|| format!("parsing {calendar}"))?;
    assert!(
        requests.iter().all(|request| [
            "POST /gmailmcp/mcp/v1",
            "POST /drivemcp/mcp/v1",
            "POST /calendarmcp/mcp/v1"
        ]
        .contains(&request.as_str())),
        "{requests:?}"
    );
    Ok(())
}

#[test]
fn an_authorized_user_credential_is_refreshed_before_the_api_call() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("google-refresh")?;
    let server = FakeGoogle::start_mcp(vec![calendar_listing(&json!([]))])?;
    std::env::set_var("CTX_GOOGLE_API_BASE", server.base());
    std::env::set_var(
        "CTX_CREDENTIAL_GOOGLE",
        r#"{"type":"authorized_user","client_id":"id","client_secret":"secret","refresh_token":"refresh-p10"}"#,
    );

    let spec = source_spec("calendar", "calendars = [\"team@example.com\"]\n")?;
    let request = fetch_request(
        &root,
        "calendar",
        "gcal",
        json!({ "calendars": ["team@example.com"] }),
    )?;
    let source = source::open(&spec, "gcal")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let requests = server.requests()?;
    let bearers = server.bearers()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert_eq!(
        requests,
        ["POST /token", "POST /calendarmcp/mcp/v1"],
        "{requests:?}"
    );
    assert_eq!(bearers, vec![ACCESS_TOKEN.to_owned()], "{bearers:?}");
    Ok(())
}

/// In Google Cloud the credential is a Secret Manager version, read with the identity the
/// metadata server hands the running job: no credential value is in the environment at all.
#[test]
fn the_google_credential_comes_from_secret_manager() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("google-secret-manager")?;
    let metadata = FakeHttp::start()?;
    let manager = FakeHttp::start()?;
    metadata.json(
        "/computeMetadata/v1/instance/service-accounts/default/token",
        200,
        &json!({ "access_token": "ya29.metadata", "expires_in": 3599 }).to_string(),
    )?;
    manager.json(
        "/v1/projects/123456789012/secrets/example-google-oauth/versions/latest:access",
        200,
        &json!({ "payload": { "data": STANDARD.encode("ya29.from-secret-manager") } }).to_string(),
    )?;
    let server = FakeGoogle::start_mcp(vec![calendar_listing(&json!([]))])?;
    std::env::set_var("CTX_GOOGLE_API_BASE", server.base());
    std::env::set_var("GCE_METADATA_HOST", metadata.address().to_string());
    std::env::set_var("CTX_SECRET_MANAGER_URL", manager.url(""));
    std::env::set_var(
        "CTX_SECRET_GOOGLE",
        "projects/123456789012/secrets/example-google-oauth",
    );

    let spec = source_spec("calendar", "calendars = [\"primary\"]\n")?;
    let request = fetch_request(
        &root,
        "calendar",
        "gcal",
        json!({ "calendars": ["primary"] }),
    )?;
    let source = source::open(&spec, "gcal")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let bearers = server.bearers()?;
    let read = manager.requests()?;

    std::env::remove_var("CTX_SECRET_GOOGLE");
    std::env::remove_var("CTX_SECRET_MANAGER_URL");
    std::env::remove_var("GCE_METADATA_HOST");
    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert_eq!(
        bearers,
        vec!["ya29.from-secret-manager".to_owned()],
        "{bearers:?}"
    );
    let access = read.first().context("the secret was read")?;
    assert_eq!(
        access.path,
        "/v1/projects/123456789012/secrets/example-google-oauth/versions/latest:access"
    );
    Ok(())
}
