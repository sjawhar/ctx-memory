//! The Drive source through Google's Drive MCP server: listings by time, cursors and their
//! migration, text and its cap, refusals, and verbatim text.

use std::path::Path;

use anyhow::{Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ctx_memory::source::{self, Request, SourceOutcome};
use serde_json::{json, Value};

use crate::fixtures::{
    fetch_from, remove_scratch, run_conformance, scratch, source_spec, timestamp,
};
use crate::support::fake_google::{
    clear_google_environment, FakeGoogle, McpCall, McpReply, McpRoute,
};

const PLAN: &str = "1QuarterlyPlanExample0000000";

/// The query of a `search_files` call's arguments.
fn query_of(arguments: &Value) -> &str {
    arguments
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The listing `search_files` answers when its query holds `fragment`.
fn listing(fragment: &str, files: Vec<Value>) -> McpRoute {
    let fragment = fragment.to_owned();
    let answer =
        Value::Object(std::iter::once(("files".to_owned(), Value::Array(files))).collect());
    McpRoute::new("drive", "search_files", McpReply::Structured(answer))
        .when(move |arguments| query_of(arguments).contains(&fragment))
}

/// The empty listing every query no other route takes answers.
fn nothing_else() -> McpRoute {
    McpRoute::new(
        "drive",
        "search_files",
        McpReply::Structured(json!({"files": []})),
    )
}

/// `reply` to every call of `tool` about the file `id`.
fn about(tool: &str, id: &str, reply: McpReply) -> McpRoute {
    let id = json!(id);
    McpRoute::new("drive", tool, reply).when(move |arguments| arguments.get("fileId") == Some(&id))
}

/// The text `read_file_content` makes of the file `id`.
fn text_of(id: &str, text: &str) -> McpRoute {
    about(
        "read_file_content",
        id,
        McpReply::Structured(json!({"fileContent": text})),
    )
}

/// The bytes `download_file_content` gives of the file `id`, in base64.
fn content_of(id: &str, bytes: &[u8]) -> McpRoute {
    about(
        "download_file_content",
        id,
        McpReply::Structured(json!({"id": id, "content": STANDARD.encode(bytes)})),
    )
}

/// Drive's error result with `code`, `status`, the `ErrorInfo` reason when given, and `message`.
fn refusal(code: i64, status: &str, reason: Option<&str>, message: &str) -> McpReply {
    let mut error = json!({"code": code, "status": status, "message": message});
    if let (Some(reason), Some(fields)) = (reason, error.as_object_mut()) {
        fields.insert(
            "details".to_owned(),
            json!([{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason, "domain": "googleapis.com"}]),
        );
    }
    McpReply::ToolError {
        text: message.to_owned(),
        google_error: Some(error),
    }
}

/// A Google document as `search_files` gives it.
fn document(id: &str, title: &str) -> Value {
    document_at(id, title, "2026-10-25T17:00:00Z")
}

/// A Google document modified at `modified`.
fn document_at(id: &str, title: &str, modified: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": modified,
        "viewUrl": format!("https://docs.google.com/document/d/{id}/edit"),
        "lastModifyingUserName": "Ada Lovelace"
    })
}

/// A fetch of the Drive source under `root`, its state directory where a fetch's is
/// (`<data_dir>/sources/<id>`, so it counts its requests in `<root>/data`), reading `cursors`, at
/// `window_end`, with 24 hours of backfill.
fn drive_request(
    root: &Path,
    config: Value,
    cursors: &[(&str, &str)],
    window_end: &str,
) -> Result<Request> {
    let Request::Fetch(mut fetch) = fetch_from(root, "drive", config, cursors, window_end, 24)?
    else {
        anyhow::bail!("fetch_from builds a fetch");
    };
    fetch.state_dir = root.join("data").join("sources").join("drive");
    Ok(Request::Fetch(fetch))
}

/// Runs the Drive source with `settings` against `server` for `request`.
fn run(server: &FakeGoogle, settings: &str, request: &Request) -> Result<SourceOutcome> {
    server.use_in_environment("ya29.drive-test");
    let spec = source_spec("drive", settings)?;
    let outcome = run_conformance(source::open(&spec, "drive")?.as_ref(), request);
    clear_google_environment();
    Ok(outcome)
}

/// The cursor a fetch proposed for `stream`.
fn cursor_of(outcome: &SourceOutcome, stream: &str) -> Option<String> {
    outcome
        .streams
        .get(stream)
        .and_then(|stream| stream.cursor.clone())
}

/// The calls of `tool`.
fn calls_of(server: &FakeGoogle, tool: &str) -> Result<Vec<McpCall>> {
    Ok(server
        .mcp_calls()?
        .into_iter()
        .filter(|call| call.tool == tool)
        .collect())
}

/// The Drive requests the usage file under `data` counts, on whatever date and credential.
fn drive_requests_counted(data: &Path) -> Result<u64> {
    let usage: Value = serde_json::from_slice(
        &std::fs::read(data.join("google-mcp-usage.json")).context("reading the usage file")?,
    )?;
    Ok(usage
        .as_object()
        .into_iter()
        .flat_map(|dates| dates.values())
        .filter_map(Value::as_object)
        .flat_map(|credentials| credentials.values())
        .filter_map(|credential| credential.pointer("/products/drive/requests")?.as_u64())
        .sum())
}

/// A first fetch lists the backfill window with `search_files`, metadata alone with the names of
/// the owner and the last modifier, the least recently changed first, reads the document's text
/// with `read_file_content`, names the window end and the revision it saw, and counts each
/// request in the data directory.
#[test]
fn drive_first_fetch_lists_by_time_and_reads_text() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-first-fetch")?;
    let server = FakeGoogle::start_mcp(vec![
        listing("modifiedTime >", vec![document(PLAN, "Quarterly plan")]),
        text_of(PLAN, "The plan is to ship in March."),
    ])?;
    let request = drive_request(&root, json!({ "meet": false }), &[], "2026-10-25T18:00:00Z")?;
    let outcome = run(&server, "meet = false\n", &request)?;
    let counted = drive_requests_counted(&root.join("data"));
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let searches = calls_of(&server, "search_files")?;
    let [search] = searches.as_slice() else {
        anyhow::bail!("want one listing, got {searches:?}");
    };
    assert_eq!(
        search.arguments,
        json!({
            "query": "modifiedTime > '2026-10-24T18:00:00Z' and trashed = false",
            "pageSize": 100,
            "orderBy": "modifiedTime asc",
            "excludeContentSnippets": true,
            "includeRichMetadata": true
        })
    );
    let reads = calls_of(&server, "read_file_content")?;
    assert_eq!(
        reads.iter().map(|call| &call.arguments).collect::<Vec<_>>(),
        [&json!({ "fileId": PLAN })]
    );
    let [record] = outcome.records.as_slice() else {
        anyhow::bail!("want one record, got {:?}", outcome.records);
    };
    assert_eq!(record.pointer, format!("drive:{PLAN}"));
    assert_eq!(record.text, "The plan is to ship in March.");
    assert_eq!(
        cursor_of(&outcome, "drive"),
        Some(format!("2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z"))
    );
    assert_eq!(counted?, 2);
    Ok(())
}

/// Refusals about the file itself, each an error result of `read_file_content`: the id, title,
/// the error, and what the warning says Drive answered.
fn file_refusals() -> Vec<(&'static str, &'static str, McpReply, &'static str)> {
    vec![
        (
            "1RestrictedPlanExample000000",
            "Restricted plan",
            refusal(
                403,
                "PERMISSION_DENIED",
                Some("cannotExportFile"),
                "This file cannot be exported by the user.",
            ),
            "Drive answered 403",
        ),
        (
            "1UnreadableNotesExample00000",
            "Unreadable notes",
            refusal(
                403,
                "PERMISSION_DENIED",
                Some("insufficientFilePermissions"),
                "The user does not have sufficient permissions for file 1UnreadableNotesExample00000.",
            ),
            "Drive answered 403",
        ),
        (
            "1DeletedNotesExample00000000",
            "Deleted notes",
            refusal(
                404,
                "NOT_FOUND",
                None,
                "File not found: 1DeletedNotesExample00000000.",
            ),
            "Drive answered 404",
        ),
        (
            "1IneligibleNotesExample00000",
            "Ineligible notes",
            McpReply::tool_error(
                "Item metadata cannot be retrieved for item 1IneligibleNotesExample00000 because it is ineligible to be used in generative AI contexts.",
            ),
            "Drive refused it",
        ),
    ]
}

/// A document Drive refuses to read for a reason that is the file itself — download restricted,
/// not readable by the user, gone, or ineligible for AI tools — is stored as its title and type
/// with a warning that names Drive's code, and does not stop the stream.
#[test]
fn a_drive_file_whose_read_is_refused_is_stored_as_metadata() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-refused-read")?;
    let refused = file_refusals();
    let mut listed = vec![document(PLAN, "Quarterly plan")];
    let mut routes = vec![text_of(PLAN, "The plan is to ship in March.")];
    for (id, title, reply, _) in &refused {
        listed.push(document(id, title));
        routes.push(about("read_file_content", id, reply.clone()));
    }
    routes.push(listing("modifiedTime >", listed));
    let server = FakeGoogle::start_mcp(routes)?;
    let request = drive_request(&root, json!({ "meet": false }), &[], "2026-10-25T18:00:00Z")?;
    let outcome = run(&server, "meet = false\n", &request)?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let stored = |id: &str| {
        outcome
            .records
            .iter()
            .find(|record| record.pointer == format!("drive:{id}"))
            .map(|record| record.text.clone())
    };
    for (id, title, _, answered) in &refused {
        assert_eq!(
            stored(id),
            Some(format!("{title} (application/vnd.google-apps.document)")),
            "{id}"
        );
        let warned =
            format!("drive:{id} {title} could not be read ({answered}); stored as metadata only");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.message == warned),
            "{warned}: {:?}",
            outcome.warnings
        );
    }
    assert_eq!(
        stored(PLAN).as_deref(),
        Some("The plan is to ship in March.")
    );
    let cursor = cursor_of(&outcome, "drive").context("the stream moved on")?;
    for (id, ..) in &refused {
        assert!(cursor.contains(id), "{cursor}");
    }
    Ok(())
}

/// The cap bounds the text a record keeps: a document's text longer than `max_export_bytes` is
/// stored up to it with a warning, and a refusal beside it is still a refusal.
#[test]
fn a_drive_text_longer_than_the_cap_is_cut_there() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-text-past-cap")?;
    let (id, title, reply, _) = file_refusals().into_iter().next().context("a refusal")?;
    let server = FakeGoogle::start_mcp(vec![
        about("read_file_content", id, reply),
        text_of(
            PLAN,
            "The plan is to ship in March, and the plan runs on past the cap.",
        ),
        listing(
            "modifiedTime >",
            vec![document(id, title), document(PLAN, "Quarterly plan")],
        ),
    ])?;
    let request = drive_request(
        &root,
        json!({ "meet": false, "max_export_bytes": 40 }),
        &[],
        "2026-10-25T18:00:00Z",
    )?;
    let outcome = run(&server, "meet = false\nmax_export_bytes = 40\n", &request)?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let stored = |pointer: &str| {
        outcome
            .records
            .iter()
            .find(|record| record.pointer == pointer)
            .map(|record| record.text.clone())
    };
    assert_eq!(
        stored(&format!("drive:{id}")),
        Some(format!("{title} (application/vnd.google-apps.document)"))
    );
    assert_eq!(
        stored(&format!("drive:{PLAN}")).as_deref(),
        Some("The plan is to ship in March, and the pl")
    );
    assert!(
        outcome.warnings.iter().any(|warning| warning.message
            == format!(
                "drive:{PLAN} Quarterly plan is longer than 40 bytes; its text stops there"
            )),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// A read that fails for a reason that is not the file — a token without the Drive scope, a
/// server error, a JSON-RPC error, Google's daily limit — ends the stream with an error that
/// names the file, stores nothing, and proposes no cursor, so the stored cursor stands and a
/// later run reads the file.
#[test]
fn a_drive_read_refused_for_the_caller_ends_the_stream_and_holds_its_cursor() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    for (case, reply, named) in [
        (
            "the scope",
            refusal(
                403,
                "PERMISSION_DENIED",
                Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT"),
                "Request had insufficient authentication scopes.",
            ),
            "insufficient authentication scopes",
        ),
        (
            "a server error",
            refusal(500, "INTERNAL", None, "Internal error encountered."),
            "Internal error encountered.",
        ),
        (
            "a JSON-RPC error",
            McpReply::RpcError {
                code: -32603,
                message: "Internal error".to_owned(),
                data: None,
            },
            "JSON-RPC error -32603",
        ),
        (
            "the daily limit",
            McpReply::daily_limit("drive"),
            "daily limit of Drive MCP requests",
        ),
    ] {
        let root = scratch("drive-caller-refusal")?;
        let server = FakeGoogle::start_mcp(vec![
            about("read_file_content", PLAN, reply),
            listing("modifiedTime >", vec![document(PLAN, "Quarterly plan")]),
        ])?;
        let stored = "2026-10-25T12:00:00Z;";
        let request = drive_request(
            &root,
            json!({ "meet": false }),
            &[("drive", stored)],
            "2026-10-25T18:00:00Z",
        )?;
        let outcome = run(&server, "meet = false\n", &request)?;
        remove_scratch(&root)?;

        assert!(outcome.records.is_empty(), "{case}: {:?}", outcome.records);
        let stream = outcome
            .streams
            .get("drive")
            .with_context(|| format!("{case}: the drive stream ended"))?;
        assert_eq!(stream.cursor, None, "{case}");
        assert!(
            stream.error.as_deref().is_some_and(|error| error
                .contains(&format!("drive:{PLAN} Quarterly plan"))
                && error.contains(named)),
            "{case}: {stream:?}"
        );
    }
    Ok(())
}

/// The cursors 0.3.9 and v0.4.22 wrote move on through MCP: a `drive` cursor of a changes token
/// and a time lists from an hour before that time, a `meet` cursor of a bare time does the same
/// under the Meet folder, and a shared drive's bare token, which names no time, stops that stream
/// with an error that asks for a rewind while the others read on.
#[test]
fn drive_cursors_an_earlier_build_wrote_list_from_an_hour_before_their_time() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-migrated-cursors")?;
    let meet_folder = "1GoogleMeetFolderExample0000";
    let edited = document_at(PLAN, "Quarterly plan", "2026-10-23T23:30:00Z");
    let server = FakeGoogle::start_mcp(vec![
        listing(
            "title = 'Google Meet'",
            vec![json!({
                "id": meet_folder,
                "title": "Google Meet",
                "mimeType": "application/vnd.google-apps.folder",
                "modifiedTime": "2026-10-01T00:00:00Z"
            })],
        ),
        listing("in ancestors", Vec::new()),
        listing("modifiedTime >", vec![edited]),
        text_of(PLAN, "Edited an hour before the old cursor."),
    ])?;
    let config = json!({ "shared_drives": ["0AEXAMPLEDRIVE"] });
    let request = drive_request(
        &root,
        config,
        &[
            ("drive", "250128@2026-10-24T00:00:00Z"),
            ("meet", "2026-10-24T00:00:00Z"),
            ("shared-drive:0AEXAMPLEDRIVE", "250128"),
        ],
        "2026-10-25T18:00:00Z",
    )?;
    let outcome = run(&server, "shared_drives = [\"0AEXAMPLEDRIVE\"]\n", &request)?;
    remove_scratch(&root)?;

    let queries = calls_of(&server, "search_files")?
        .iter()
        .map(|call| query_of(&call.arguments).to_owned())
        .collect::<Vec<_>>();
    for wanted in [
        "modifiedTime > '2026-10-23T23:00:00Z' and trashed = false".to_owned(),
        format!("'{meet_folder}' in ancestors and modifiedTime > '2026-10-23T23:00:00Z' and trashed = false"),
    ] {
        assert!(queries.contains(&wanted), "{wanted}: {queries:?}");
    }
    assert!(
        !queries.iter().any(|query| query.contains("0AEXAMPLEDRIVE")),
        "{queries:?}"
    );
    assert_eq!(
        outcome
            .records
            .iter()
            .map(|record| record.pointer.as_str())
            .collect::<Vec<_>>(),
        [format!("drive:{PLAN}")]
    );
    assert_eq!(
        cursor_of(&outcome, "drive").as_deref(),
        Some("2026-10-25T18:00:00Z;")
    );
    assert_eq!(
        cursor_of(&outcome, "meet").as_deref(),
        Some("2026-10-25T18:00:00Z;")
    );
    let shared = outcome
        .streams
        .get("shared-drive:0AEXAMPLEDRIVE")
        .context("the shared drive's stream ended")?;
    assert_eq!(shared.cursor, None);
    assert!(
        shared
            .error
            .as_deref()
            .is_some_and(|error| error.contains("[[ingest.rewind]]")),
        "{shared:?}"
    );
    Ok(())
}

/// Each record a fetch stored, with whether it is context.
fn carried(outcome: &SourceOutcome) -> Vec<(String, bool)> {
    outcome
        .records
        .iter()
        .map(|record| (record.pointer.clone(), record.context))
        .collect()
}

/// A file changed after the window ended is left out of it, and the next window, whose listing
/// asks from an hour before the cursor's time, stores it as a record of its own.
#[test]
fn a_drive_file_changed_after_the_window_reaches_the_next_window() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-after-window")?;
    let later = document_at(
        "1LaterEditExample00000000000",
        "Later edit",
        "2026-10-25T18:30:00Z",
    );
    let server = FakeGoogle::start_mcp(vec![
        listing("modifiedTime > '2026-10-25T17:00:00Z'", vec![later.clone()]),
        listing(
            "modifiedTime >",
            vec![document(PLAN, "Quarterly plan"), later],
        ),
        text_of(PLAN, "The plan is to ship in March."),
        text_of(
            "1LaterEditExample00000000000",
            "Edited after the window ended.",
        ),
    ])?;
    let first = run(
        &server,
        "meet = false\n",
        &drive_request(&root, json!({ "meet": false }), &[], "2026-10-25T18:00:00Z")?,
    )?;
    let first_cursor = cursor_of(&first, "drive").unwrap_or_default();
    let next = run(
        &server,
        "meet = false\n",
        &drive_request(
            &root,
            json!({ "meet": false }),
            &[("drive", &first_cursor)],
            "2026-10-25T19:00:00Z",
        )?,
    )?;
    remove_scratch(&root)?;

    assert!(!first.has_errors(), "{:#?}", first.streams);
    assert_eq!(carried(&first), [(format!("drive:{PLAN}"), false)]);
    assert_eq!(
        first_cursor,
        format!("2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z")
    );
    assert!(!next.has_errors(), "{:#?}", next.streams);
    assert_eq!(
        carried(&next),
        [("drive:1LaterEditExample00000000000".to_owned(), false)]
    );
    assert_eq!(
        cursor_of(&next, "drive"),
        Some("2026-10-25T19:00:00Z;1LaterEditExample00000000000@2026-10-25T18:30:00Z".to_owned())
    );
    Ok(())
}

/// A file dated 2100-01-01: a date this far ahead can only come from a wrong clock, and waiting
/// for the clock to pass it would hold every later change behind it. The window stores it at
/// its end, which the host accepts, and the cursor moves on.
#[test]
fn a_drive_file_dated_in_the_future_is_stored_and_the_cursor_moves() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-future-dated")?;
    let skewed = "1SkewedClockExample000000000";
    let server = FakeGoogle::start_mcp(vec![
        listing(
            "modifiedTime >",
            vec![
                document_at(skewed, "Skewed clock", "2100-01-01T00:00:00Z"),
                document(PLAN, "Quarterly plan"),
            ],
        ),
        text_of(skewed, "Dated by a wrong clock."),
        text_of(PLAN, "The plan is to ship in March."),
    ])?;
    let request = drive_request(
        &root,
        json!({ "meet": false }),
        &[("drive", "token-1@2026-10-24T00:00:00Z")],
        "2026-10-25T18:00:00Z",
    )?;
    let outcome = run(&server, "meet = false\n", &request)?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let window_end = timestamp("2026-10-25T18:00:00Z")?;
    let stored = outcome
        .records
        .iter()
        .find(|record| record.pointer == format!("drive:{skewed}"))
        .context("the future-dated file is stored")?;
    assert_eq!((stored.ts, stored.context), (window_end, false));
    assert!(outcome
        .records
        .iter()
        .any(|record| record.pointer == format!("drive:{PLAN}")));
    assert_eq!(
        cursor_of(&outcome, "drive"),
        Some(format!(
            "2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z,{skewed}@2100-01-01T00:00:00Z"
        ))
    );
    Ok(())
}

/// A listing is read page by page, each page asking with the token of the one before, and a
/// file Google names on two pages is stored once.
#[test]
fn a_drive_listing_is_read_page_by_page_and_keeps_one_copy_per_file() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-pages")?;
    let pdf = |id: &str| {
        json!({
            "id": id,
            "title": format!("{id}.pdf"),
            "mimeType": "application/pdf",
            "modifiedTime": "2026-10-25T17:00:00Z"
        })
    };
    let (first, second) = (
        "1FirstPagePdfExample00000000",
        "1SecondPagePdfExample0000000",
    );
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [pdf(first), pdf(second)]})),
        )
        .when(|arguments| arguments.get("pageToken") == Some(&json!("page-2"))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [pdf(first)], "nextPageToken": "page-2"})),
        ),
        text_of(first, "The first PDF."),
        text_of(second, "The second PDF."),
    ])?;
    let request = drive_request(&root, json!({ "meet": false }), &[], "2026-10-25T18:00:00Z")?;
    let outcome = run(&server, "meet = false\n", &request)?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let pointers: Vec<&str> = outcome
        .records
        .iter()
        .map(|record| record.pointer.as_str())
        .collect();
    assert_eq!(
        pointers,
        [format!("drive:{first}"), format!("drive:{second}")]
    );
    assert_eq!(calls_of(&server, "search_files")?.len(), 2);
    assert_eq!(calls_of(&server, "read_file_content")?.len(), 2);
    Ok(())
}

/// A `ctx fetch` of a Drive source asks Google's Drive MCP server alone, never a REST path of
/// the Drive API, declares its text verbatim, and `ctx cite verify` checks a quote against it.
#[test]
fn a_drive_fetch_asks_the_mcp_server_alone_and_cite_verify_checks_its_quote() -> Result<()> {
    let root = scratch("drive-verbatim")?;
    let tree = root.join("tree");
    let data = root.join("data");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\n",
    )?;
    std::fs::write(
        tree.join("decision.md"),
        format!("---\ntype: decision\nstatus: open\nquote: \"ship in March\"\nsource: \"drive:{PLAN}\"\n---\n"),
    )?;
    let server = FakeGoogle::start_mcp(vec![
        listing(
            "title = 'Google Meet'",
            vec![json!({
                "id": "1GoogleMeetFolderExample0000",
                "title": "Google Meet",
                "mimeType": "application/vnd.google-apps.folder",
                "modifiedTime": "2026-10-01T00:00:00Z"
            })],
        ),
        listing("in ancestors", Vec::new()),
        listing("modifiedTime >", vec![document(PLAN, "Quarterly plan")]),
        text_of(PLAN, "The plan is to ship in March."),
        nothing_else(),
    ])?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;

    let fetched = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory", tree_text, "fetch"])
        .args(["--window-end", "2026-10-25T18:00:00Z"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", &data)
        .env("CTX_GOOGLE_API_BASE", server.base())
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.drive-verbatim")
        .output()
        .context("running the Drive fetch")?;
    assert!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let sources: Value = serde_json::from_slice(&std::fs::read(data.join("sources.json"))?)?;
    let counted = drive_requests_counted(&data);

    let verified = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory", tree_text, "cite", "verify"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", &data)
        .output()
        .context("running citation verification")?;
    remove_scratch(&root)?;

    let requests = server.requests()?;
    assert!(
        requests
            .iter()
            .all(|request| request == "POST /drivemcp/mcp/v1"),
        "{requests:?}"
    );
    assert!(
        !requests.iter().any(|request| request.contains("/drive/v3")),
        "{requests:?}"
    );
    // The Meet folder's lookup and its listing, the `drive` listing, and the read.
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert_eq!(counted?, 4);
    assert_eq!(
        sources
            .pointer("/sources/drive/verbatim")
            .and_then(Value::as_bool),
        Some(true),
        "{sources}"
    );
    assert_eq!(verified.status.code(), Some(0));
    let response: Value = serde_json::from_slice(&verified.stdout)?;
    let report = response.get("data").context("verification has data")?;
    assert_eq!(report.get("checked").and_then(Value::as_u64), Some(1));
    assert_eq!(
        report
            .get("skipped")
            .and_then(|skipped| skipped.get("drive")),
        None,
        "{report}"
    );
    assert_eq!(
        report.get("broken").and_then(Value::as_array).map(Vec::len),
        Some(0)
    );
    Ok(())
}

/// The one shared drive these tests follow, and the stream the source reads it on.
const SHARED_DRIVE: &str = "0AEXAMPLEDRIVE";
const SHARED_DRIVE_STREAM: &str = "shared-drive:0AEXAMPLEDRIVE";

/// A configured shared drive is listed through its ancestors on its own stream; the next fetch,
/// with nothing new, lists it again from an hour before its cursor, finds only the revision it
/// saw, reads nothing, makes that one call, and still names the revision as seen while it is
/// less than an hour before the window end.
#[test]
fn a_configured_shared_drive_is_listed_through_its_ancestors() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("shared-drive")?;
    let orchard = "1OrchardFirstExample0000000";
    let mut listed = document_at(orchard, "Orchard meeting", "2026-10-25T17:30:00Z");
    if let Some(fields) = listed.as_object_mut() {
        fields.insert("sharedDriveId".to_owned(), json!(SHARED_DRIVE));
    }
    let server = FakeGoogle::start_mcp(vec![
        listing(&format!("'{SHARED_DRIVE}' in ancestors"), vec![listed]),
        text_of(orchard, "The orchard meeting transcript."),
    ])?;
    let settings = format!("changes = false\nmeet = false\nshared_drives = [\"{SHARED_DRIVE}\"]\n");
    let config = json!({ "changes": false, "meet": false, "shared_drives": [SHARED_DRIVE] });
    let first = run(
        &server,
        &settings,
        &drive_request(&root, config.clone(), &[], "2026-10-25T18:00:00Z")?,
    )?;
    let first_calls = server.mcp_calls()?.len();
    let cursor = cursor_of(&first, SHARED_DRIVE_STREAM).unwrap_or_default();
    let later = run(
        &server,
        &settings,
        &drive_request(
            &root,
            config,
            &[(SHARED_DRIVE_STREAM, &cursor)],
            "2026-10-25T18:15:00Z",
        )?,
    )?;
    let calls = server.mcp_calls()?;
    remove_scratch(&root)?;

    assert!(!first.has_errors(), "{first:?}");
    let [record] = first.records.as_slice() else {
        anyhow::bail!("expected one shared-drive document: {first:?}");
    };
    assert_eq!(record.pointer, format!("drive:{orchard}"));
    assert_eq!(record.stream, SHARED_DRIVE_STREAM);
    assert_eq!(record.text, "The orchard meeting transcript.");
    assert_eq!(
        cursor,
        format!("2026-10-25T18:00:00Z;{orchard}@2026-10-25T17:30:00Z")
    );
    let (first_calls, later_calls) = calls
        .split_at_checked(first_calls)
        .context("the recording holds both fetches")?;
    assert_eq!(
        first_calls
            .first()
            .map(|call| query_of(&call.arguments).to_owned()),
        Some(format!(
            "'{SHARED_DRIVE}' in ancestors and modifiedTime > '2026-10-24T18:00:00Z' and trashed = false"
        ))
    );

    assert!(!later.has_errors(), "{later:?}");
    assert!(later.records.is_empty(), "{:?}", later.records);
    let [only] = later_calls else {
        anyhow::bail!("want one call with nothing new, got {later_calls:?}");
    };
    assert_eq!(only.tool, "search_files");
    assert_eq!(
        query_of(&only.arguments),
        format!("'{SHARED_DRIVE}' in ancestors and modifiedTime > '2026-10-25T17:00:00Z' and trashed = false")
    );
    assert_eq!(
        cursor_of(&later, SHARED_DRIVE_STREAM),
        Some(format!(
            "2026-10-25T18:15:00Z;{orchard}@2026-10-25T17:30:00Z"
        ))
    );
    Ok(())
}

/// A plain-text file a meeting recorder uploads, and one Drive names longer than the cap.
const TEXT_FILE: &str = "1WeeklySyncOriginalTextExampl";
const LONG_TEXT_FILE: &str = "1LongSyncOriginalTextExample";

/// What a `ctx fetch` of one Drive source, then a `ctx --json resolve` on its data, gave.
struct FetchedThenResolved {
    fetched: std::process::Output,
    resolved: std::process::Output,
    /// Every call the fake Drive MCP server answered.
    calls: Vec<McpCall>,
}

/// Runs a text-mode `ctx fetch` of one Drive source, with `meet = false` and `settings`, against
/// `routes`, for the window that ends at 2026-10-25T18:00:00Z, then `ctx --json resolve` of
/// `pointers` on the data the fetch wrote.
fn fetch_then_resolve(
    label: &str,
    routes: Vec<McpRoute>,
    settings: &str,
    pointers: &[&str],
) -> Result<FetchedThenResolved> {
    let root = scratch(label)?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n{settings}"),
    )?;
    let server = FakeGoogle::start_mcp(routes)?;
    let ctx = |arguments: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(&tree)
            .args(arguments)
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_GOOGLE_API_BASE", server.base())
            .env("CTX_CREDENTIAL_GOOGLE", "ya29.drive-test")
            .output()
    };
    let fetched = ctx(&["fetch", "--window-end", "2026-10-25T18:00:00Z"]);
    let resolved = ctx(&[&["--json", "resolve"], pointers].concat());
    let calls = server.mcp_calls();
    remove_scratch(&root)?;
    Ok(FetchedThenResolved {
        fetched: fetched.context("running the Drive fetch")?,
        resolved: resolved.context("running the resolve")?,
        calls: calls?,
    })
}

/// A text file the listing names is downloaded (`download_file_content`) and stored as its text,
/// so `ctx resolve` answers that text. A text file Drive names longer than `max_export_bytes` is
/// not downloaded: it is stored by title and type, and the fetch's log carries one warning line
/// that names it. Neither is read as a document.
#[test]
fn a_text_file_is_downloaded_stored_and_resolved() -> Result<()> {
    let transcript = "Ada: we ship in March.\nGrace: agreed, March it is.";
    let uploaded = |id: &str, title: &str, size: usize| {
        json!({
            "id": id,
            "title": title,
            "mimeType": "text/plain",
            "modifiedTime": "2026-10-25T17:00:00Z",
            "fileSize": size.to_string()
        })
    };
    let routes = vec![
        content_of(TEXT_FILE, transcript.as_bytes()),
        listing(
            "modifiedTime >",
            vec![
                uploaded(
                    TEXT_FILE,
                    "Weekly sync 2026-10-25_original.txt",
                    transcript.len(),
                ),
                uploaded(LONG_TEXT_FILE, "Long sync 2026-10-25_original.txt", 65),
            ],
        ),
    ];
    let text_pointer = format!("drive:{TEXT_FILE}");
    let long_pointer = format!("drive:{LONG_TEXT_FILE}");
    let FetchedThenResolved {
        fetched,
        resolved,
        calls,
    } = fetch_then_resolve(
        "drive-text-file",
        routes,
        "max_export_bytes = 64\n",
        &[&text_pointer, &long_pointer],
    )?;

    let log = String::from_utf8(fetched.stdout)?;
    assert!(
        fetched.status.success(),
        "{log}{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let downloads: Vec<&McpCall> = calls
        .iter()
        .filter(|call| call.tool == "download_file_content")
        .collect();
    let [download] = downloads.as_slice() else {
        anyhow::bail!("want one download, got {calls:?}");
    };
    assert_eq!(download.arguments, json!({ "fileId": TEXT_FILE }));
    assert!(
        !calls.iter().any(|call| call.tool == "read_file_content"),
        "{calls:?}"
    );
    let warned: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(&long_pointer))
        .collect();
    let [line] = warned.as_slice() else {
        anyhow::bail!("want one log line naming {long_pointer}: {log}");
    };
    assert!(line.starts_with("warning: "), "{line}");
    for named in ["Long sync 2026-10-25_original.txt", "65", "64 bytes"] {
        assert!(line.contains(named), "{named}: {line}");
    }
    assert!(!log.contains(&text_pointer), "{log}");

    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    let answer: Value = serde_json::from_slice(&resolved.stdout)?;
    let text_of = |index: usize| {
        answer
            .pointer(&format!("/data/results/{index}/text"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    assert!(
        text_of(0).is_some_and(|text| text.contains(transcript)),
        "{answer}"
    );
    assert!(
        text_of(1)
            .is_some_and(|text| text.contains("Long sync 2026-10-25_original.txt (text/plain)")),
        "{answer}"
    );
    Ok(())
}

/// A text file Drive will not let the caller download, `403 cannotDownloadFile` (its owner, a
/// shared drive's rule or a data loss prevention rule turned download off, or it is one of Meet's
/// chat files), is stored by title and type with a warning, and the stream's cursor moves past
/// it: on the first fetch, and on the next, whose listing names it again, changed, beside a
/// Google document.
#[test]
fn a_text_file_drive_will_not_download_moves_the_cursor_on_every_run() -> Result<()> {
    let chat = |modified: &str| {
        json!({
            "id": TEXT_FILE,
            "title": "Weekly sync - Chat",
            "mimeType": "text/plain",
            "modifiedTime": modified,
            "fileSize": "64"
        })
    };
    let routes = vec![
        listing(
            "modifiedTime > '2026-10-25T17:00:00Z'",
            vec![
                chat("2026-10-25T18:30:00Z"),
                document_at(PLAN, "Quarterly plan", "2026-10-25T18:30:00Z"),
            ],
        ),
        listing(
            "modifiedTime >",
            vec![
                chat("2026-10-25T17:00:00Z"),
                document(PLAN, "Quarterly plan"),
            ],
        ),
        about(
            "download_file_content",
            TEXT_FILE,
            refusal(
                403,
                "PERMISSION_DENIED",
                Some("cannotDownloadFile"),
                "This file cannot be downloaded by the user.",
            ),
        ),
        text_of(PLAN, "The plan is to ship in March."),
    ];
    let root = scratch("drive-text-cannot-download")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n",
    )?;
    let server = FakeGoogle::start_mcp(routes)?;
    let ctx = |arguments: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(&tree)
            .args(arguments)
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_GOOGLE_API_BASE", server.base())
            .env("CTX_CREDENTIAL_GOOGLE", "ya29.drive-test")
            .output()
    };
    let first = ctx(&["fetch", "--window-end", "2026-10-25T18:00:00Z"]);
    let second = ctx(&["fetch", "--window-end", "2026-10-25T19:00:00Z"]);
    let resolved = ctx(&["--json", "resolve", &format!("drive:{TEXT_FILE}")]);
    remove_scratch(&root)?;

    for (run, fetched, at) in [("first", first?, "17:00"), ("second", second?, "18:30")] {
        let log = String::from_utf8(fetched.stdout)?;
        assert!(
            fetched.status.success(),
            "{run}: {log}{}",
            String::from_utf8_lossy(&fetched.stderr)
        );
        let end = if run == "first" { "18:00" } else { "19:00" };
        let cursor = format!(
            "2026-10-25T{end}:00Z;{PLAN}@2026-10-25T{at}:00Z,{TEXT_FILE}@2026-10-25T{at}:00Z"
        );
        assert!(
            log.contains(&format!("advanced drive drive {cursor}")),
            "{run}: {log}"
        );
        let warned: Vec<&str> = log
            .lines()
            .filter(|line| line.contains(&format!("drive:{TEXT_FILE}")))
            .collect();
        let [line] = warned.as_slice() else {
            anyhow::bail!("{run}: want one log line naming the file: {log}");
        };
        assert!(
            line.contains("could not be downloaded (Drive answered 403)"),
            "{run}: {line}"
        );
    }
    let resolved = resolved?;
    let answer: Value = serde_json::from_slice(&resolved.stdout)?;
    assert!(
        answer
            .pointer("/data/results/0/text")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("Weekly sync - Chat (text/plain)")),
        "{answer}"
    );
    Ok(())
}
