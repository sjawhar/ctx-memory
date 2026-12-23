//! Google credentials and the checks that span Google sources: the calendar source, the cursors
//! a whole Google fetch saves, a refreshed credential and one read from Secret Manager.

use anyhow::{Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat};
use ctx_memory::source;
use serde_json::{json, Value};

use crate::fixtures::{fetch_request, remove_scratch, run_conformance, scratch, source_spec};
use crate::support::fake_google::{clear_google_environment, FakeGoogle, McpReply, McpRoute};
use crate::support::fake_http::FakeHttp;

#[test]
fn calendar_fetch_calls_the_configured_calendar_id() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("calendar-id")?;
    let server = FakeGoogle::start(vec![(
        "/calendar/v3/calendars/team%40example.com/events",
        json!({
            "items": [{
                "id": "EVENT-EXAMPLE",
                "summary": "Weekly sync",
                "updated": "2026-10-25T17:00:00Z",
                "start": {"dateTime": "2026-10-25T09:00:00Z"},
                "end": {"dateTime": "2026-10-25T10:00:00Z"},
                "attendees": [{"email": "alice@example.com", "responseStatus": "accepted"}]
            }],
            "nextSyncToken": "sync-2"
        }),
    )])?;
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
    let requests = server.requests()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert!(
        requests
            .iter()
            .any(|request| request.contains("team%40example.com")),
        "{requests:?}"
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
    // The cursor names the sync token Google gave, and the time the calendar is stored
    // through, which a run whose token Google refuses lists from.
    let (token, stored_through) = cursor
        .rsplit_once('@')
        .context("the cursor carries the time it is stored through")?;
    assert_eq!(token, "sync-2");
    DateTime::parse_from_rfc3339(stored_through)
        .with_context(|| format!("parsing {stored_through}"))?;
    Ok(())
}

/// A listing expands a yearly series with no end into decades of instances. Through the real
/// HTTP client, the fetch asks Google for nothing past the horizon, 400 days past the window end,
/// and records nothing past it even from a reply that holds more.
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
                "eventType": "birthday",
                "recurringEventId": "BIRTHDAY-EXAMPLE",
                "start": {"date": format!("{year}-11-03")},
                "end": {"date": format!("{year}-11-04")}
            })
        })
        .collect::<Vec<_>>();
    let server = FakeGoogle::start(vec![(
        "/calendar/v3/calendars/team%40example.com/events",
        json!({"items": instances, "nextSyncToken": "sync-2"}),
    )])?;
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
    let requests = server.requests()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    // A fetch with no cursor makes one listing. The window ends 2026-10-25T18:00:00Z; Google is
    // asked for a day past the horizon, since it places an all-day event by the calendar's time
    // zone.
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests
            .iter()
            .all(|request| request.contains("timeMax=2027-11-30T18%3A00%3A00Z")),
        "{requests:?}"
    );
    let starts = outcome
        .records
        .iter()
        .map(|record| record.ts.to_rfc3339_opts(SecondsFormat::Secs, true))
        .collect::<Vec<_>>();
    assert_eq!(starts, ["2026-11-03T00:00:00Z", "2027-11-03T00:00:00Z"]);
    Ok(())
}

/// Through the `ctx` binary: a fetch stores an occurrence of a series in its slot next June; the
/// next fetch's sync token names that occurrence moved to 500 days past the window end, past the
/// horizon. `ctx resolve` then serves it at its new start.
#[test]
fn a_stored_occurrence_moved_past_the_horizon_resolves_at_its_new_start() -> Result<()> {
    let root = scratch("calendar-moved-occurrence")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let occurrence = |start: &str, end: &str| {
        json!({
            "id": "EVENT-SERIES_20270614",
            "summary": "Quarterly review",
            "recurringEventId": "EVENT-SERIES",
            "originalStartTime": {"dateTime": "2027-06-14T08:00:00Z"},
            "start": {"dateTime": start},
            "end": {"dateTime": end}
        })
    };
    // The sync token the first fetch keeps names the move; any other listing, by time, still has
    // the occurrence in its slot.
    let server = FakeGoogle::start(vec![
        (
            "syncToken=sync-2",
            json!({
                "items": [occurrence("2028-03-08T18:00:00Z", "2028-03-08T19:00:00Z")],
                "nextSyncToken": "sync-3"
            }),
        ),
        (
            "/calendar/v3/calendars/primary/events",
            json!({
                "items": [occurrence("2027-06-14T08:00:00Z", "2027-06-14T09:00:00Z")],
                "nextSyncToken": "sync-2"
            }),
        ),
    ])?;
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
    let requests = server.requests()?;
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
    assert!(before.contains("2027-06-14T08:00:00Z"), "{before}");
    let after = text(&after)?;
    assert!(after.contains("2028-03-08T18:00:00Z"), "{after}");
    assert!(!after.contains("2027-06-14T08:00:00Z"), "{after}");
    assert!(
        requests
            .iter()
            .any(|request| request.contains("syncToken=sync-2")),
        "{requests:?}"
    );
    let cursors: Value = serde_json::from_slice(&cursors?)?;
    let cursor = cursors
        .pointer("/sources/calendar/primary/cursor")
        .and_then(Value::as_str)
        .with_context(|| format!("the calendar cursor is saved: {cursors}"))?;
    assert_eq!(cursor, "sync-3@2026-10-25T19:00:00Z");
    Ok(())
}

/// Through the `ctx` binary: a fetch stores a meeting; the next fetch's sync token names it
/// cancelled, as Google names a deleted event, by its id and status alone. `ctx resolve` then
/// serves the meeting as cancelled.
#[test]
fn a_stored_event_named_cancelled_resolves_as_cancelled() -> Result<()> {
    let root = scratch("calendar-cancelled")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let server = FakeGoogle::start(vec![
        (
            "syncToken=sync-2",
            json!({
                "items": [{"id": "EVENT-MEETING", "status": "cancelled"}],
                "nextSyncToken": "sync-3"
            }),
        ),
        (
            "/calendar/v3/calendars/primary/events",
            json!({
                "items": [{
                    "id": "EVENT-MEETING",
                    "summary": "Planning",
                    "start": {"dateTime": "2026-10-25T09:00:00Z"},
                    "end": {"dateTime": "2026-10-25T10:00:00Z"}
                }],
                "nextSyncToken": "sync-2"
            }),
        ),
    ])?;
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
    let list = list?;
    assert!(list.contains("EVENT-MEETING"), "{list}");
    Ok(())
}

#[test]
fn a_google_fetch_saves_the_cursor_each_api_gave_it() -> Result<()> {
    let root = scratch("google-cursors")?;
    let tree = root.join("tree");
    let data = root.join("data");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"gmail\"\nkind = \"gmail\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n\n[[sources]]\nid = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
    )?;
    let server = FakeGoogle::start_with(
        vec![
            (
                "/drive/v3/changes/startPageToken",
                200,
                json!({"startPageToken": "4897"}).to_string(),
            ),
            ("/drive/v3/files", 200, json!({"files": []}).to_string()),
            (
                "/calendar/v3/calendars/primary/events",
                200,
                json!({"items": [], "nextSyncToken": "sync-2"}).to_string(),
            ),
        ],
        vec![McpRoute::new(
            "gmail",
            "search_threads",
            McpReply::Structured(json!({})),
        )],
    )?;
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
    remove_scratch(&root)?;

    // The fetch itself moves each stream's cursor; there is no separate advance command.
    // Each cursor names what its API gave, and the time the stream is stored through, which a
    // run whose sync token or changes token the API refuses lists from. Gmail's names the time
    // its search reached and the messages it saw in the hour before, none here.
    let gmail = cursors
        .pointer("/sources/gmail/me/cursor")
        .and_then(Value::as_str)
        .with_context(|| format!("the gmail cursor is saved: {cursors}"))?;
    let (through, seen) = gmail
        .split_once(';')
        .with_context(|| format!("{gmail} names the messages it saw"))?;
    assert_eq!(seen, "", "{cursors}");
    DateTime::parse_from_rfc3339(through).with_context(|| format!("parsing {through}"))?;
    for (path, token) in [
        ("/sources/calendar/primary/cursor", "sync-2"),
        ("/sources/drive/drive/cursor", "4897"),
    ] {
        let cursor = cursors
            .pointer(path)
            .and_then(Value::as_str)
            .with_context(|| format!("{path} is saved: {cursors}"))?;
        let (saved, stored_through) = cursor
            .rsplit_once('@')
            .with_context(|| format!("{cursor} carries the time it is stored through"))?;
        assert_eq!(saved, token, "{cursors}");
        DateTime::parse_from_rfc3339(stored_through)
            .with_context(|| format!("parsing {stored_through}"))?;
    }
    Ok(())
}

#[test]
fn an_authorized_user_credential_is_refreshed_before_the_api_call() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("google-refresh")?;
    let server = FakeGoogle::start(vec![
        (
            "/token",
            json!({"access_token": "ya29.refreshed", "expires_in": 3599}),
        ),
        (
            "/calendar/v3/calendars/team%40example.com/events",
            json!({"items": [], "nextSyncToken": "sync-2"}),
        ),
    ])?;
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
        requests.first().map(String::as_str),
        Some("POST /token"),
        "{requests:?}"
    );
    assert_eq!(bearers, vec!["ya29.refreshed".to_owned()], "{bearers:?}");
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
    let server = FakeGoogle::start(vec![(
        "/calendar/v3/calendars/primary/events",
        json!({"items": [], "nextSyncToken": "sync-2"}),
    )])?;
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
