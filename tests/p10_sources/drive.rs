//! The Drive source: start tokens, the changes feed, relistings, export refusals and verbatim
//! text.

use anyhow::{Context as _, Result};
use ctx_memory::source::{self, Request, SourceOutcome};
use serde_json::{json, Value};

use crate::fixtures::{
    fetch_from, fetch_request, remove_scratch, run_conformance, scratch, source_spec, timestamp,
};
use crate::support::fake_google::{clear_google_environment, FakeGoogle, Route};

#[test]
fn drive_first_fetch_takes_a_start_page_token_and_exports_text() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-first-fetch")?;
    let server = FakeGoogle::start(vec![
        (
            "/drive/v3/changes/startPageToken",
            json!({"startPageToken": "token-1"}),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            json!("The plan is to ship in March."),
        ),
        (
            "/drive/v3/files",
            json!({"files": [{
                "id": "1QuarterlyPlanExample0000000",
                "name": "Quarterly plan",
                "mimeType": "application/vnd.google-apps.document",
                "modifiedTime": "2026-10-25T17:00:00Z"
            }]}),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");

    let spec = source_spec("drive", "meet = false\n")?;
    let request = fetch_request(&root, "drive", "drive", json!({ "meet": false }))?;
    let source = source::open(&spec, "drive")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let requests = server.requests()?;

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert!(
        requests
            .iter()
            .any(|request| request.contains("/drive/v3/changes/startPageToken")),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.contains("mimeType=text%2Fplain")),
        "{requests:?}"
    );
    // The token was taken before the listing, so the listing carries no upper bound: a file
    // changed between the window's end and that read is in neither bound otherwise.
    let listing = requests
        .iter()
        .find(|request| request.contains("/drive/v3/files?"))
        .context("the first fetch listed files")?;
    assert!(listing.contains("modifiedTime+%3E"), "{listing}");
    assert!(!listing.contains("%3C"), "{listing}");
    let record = outcome
        .records
        .first()
        .context("the fetch stored a record")?;
    assert_eq!(record.pointer, "drive:1QuarterlyPlanExample0000000");
    // The export route answers with a JSON string, so its bytes carry the quotes.
    assert!(
        record.text.contains("The plan is to ship in March."),
        "{}",
        record.text
    );
    assert_eq!(
        outcome
            .streams
            .get("drive")
            .and_then(|stream| stream.cursor.clone()),
        Some("token-1@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// A Drive error reply as Google writes it, with its reason beside the message.
fn drive_error(status: u16, reason: &str, message: &str) -> String {
    json!({"error": {
        "code": status,
        "errors": [{"domain": "global", "reason": reason, "message": message}],
        "message": message
    }})
    .to_string()
}

/// A Google document as a Drive listing or the changes feed names it.
fn google_document(id: &str, name: &str) -> Value {
    google_document_at(id, name, "2026-10-25T17:00:00Z")
}

/// A Google document modified at `modified`, as a Drive listing names it.
fn google_document_at(id: &str, name: &str, modified: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": modified
    })
}

/// Export refusals that are about the file itself: the document, its name, its export route,
/// and Drive's reason and message.
const FILE_REFUSALS: [(&str, &str, &str, &str, &str); 4] = [
    (
        "1RestrictedPlanExample000000",
        "Restricted plan",
        "/drive/v3/files/1RestrictedPlanExample000000/export",
        "cannotExportFile",
        "This file cannot be exported by the user.",
    ),
    (
        "1HugeSheetExample00000000000",
        "Huge sheet",
        "/drive/v3/files/1HugeSheetExample00000000000/export",
        "exportSizeLimitExceeded",
        "This file is too large to be exported.",
    ),
    (
        "1UnreadableNotesExample00000",
        "Unreadable notes",
        "/drive/v3/files/1UnreadableNotesExample00000/export",
        "insufficientFilePermissions",
        "The user does not have sufficient permissions for file 1UnreadableNotesExample00000.",
    ),
    (
        // Drive's live answer on 2026-10-28 to an export of a file that is not a Docs Editors
        // file.
        "1VidsExplainerExample0000000",
        "Vids explainer",
        "/drive/v3/files/1VidsExplainerExample0000000/export",
        "fileNotExportable",
        "Export only supports Docs Editors files.",
    ),
];

#[test]
fn a_drive_file_whose_export_is_refused_is_stored_as_metadata() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-refused-export")?;
    // Each refusal is about the file itself. The deleted document's export has no route, so
    // this server answers it 404 `notFound`, as Drive does for a file deleted after the listing
    // named it.
    let refused = FILE_REFUSALS;
    let mut routes = vec![
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-1"}).to_string(),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            200,
            json!("The plan is to ship in March.").to_string(),
        ),
    ];
    let mut listed = vec![
        google_document("1QuarterlyPlanExample0000000", "Quarterly plan"),
        google_document("1DeletedNotesExample00000000", "Deleted notes"),
    ];
    for (id, name, route, reason, message) in refused {
        routes.push((route, 403, drive_error(403, reason, message)));
        listed.push(google_document(id, name));
    }
    routes.push((
        "/drive/v3/files?",
        200,
        json!({"files": listed}).to_string(),
    ));
    let server = FakeGoogle::start_answering(routes)?;
    server.use_in_environment("ya29.drive-test");

    let spec = source_spec("drive", "meet = false\n")?;
    let request = fetch_request(&root, "drive", "drive", json!({ "meet": false }))?;
    let source = source::open(&spec, "drive")?;
    let outcome = run_conformance(source.as_ref(), &request);

    clear_google_environment();
    remove_scratch(&root)?;

    // A file Drive will not export does not stop the stream.
    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    let stored = |id: &str| {
        outcome
            .records
            .iter()
            .find(|record| record.pointer == format!("drive:{id}"))
            .map(|record| record.text.clone())
    };
    let warned = |id: &str, status: &str| {
        outcome.warnings.iter().any(|warning| {
            warning.message.contains(&format!("drive:{id}")) && warning.message.contains(status)
        })
    };
    assert_eq!(
        stored("1DeletedNotesExample00000000").as_deref(),
        Some("Deleted notes (application/vnd.google-apps.document)")
    );
    assert!(
        warned("1DeletedNotesExample00000000", "404"),
        "{:?}",
        outcome.warnings
    );
    for (id, name, _, reason, _) in refused {
        assert_eq!(
            stored(id),
            Some(format!("{name} (application/vnd.google-apps.document)")),
            "{reason}"
        );
        assert!(warned(id, "403"), "{reason}: {:?}", outcome.warnings);
    }
    assert!(stored("1QuarterlyPlanExample0000000")
        .is_some_and(|text| text.contains("The plan is to ship in March.")));
    assert_eq!(
        outcome
            .streams
            .get("drive")
            .and_then(|stream| stream.cursor.clone()),
        Some("token-1@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// The export cap bounds the text a record keeps, not Drive's error reply: a refusal about the
/// file is read whole under a cap shorter than the reply, so the file is stored as metadata and
/// the stream goes on. Control: the cap still cuts the export of a document Drive answers.
#[test]
fn a_refusal_longer_than_the_export_cap_is_still_a_refusal() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-refusal-past-cap")?;
    let (id, name, route, reason, message) = FILE_REFUSALS[0];
    let server = FakeGoogle::start_answering(vec![
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-1"}).to_string(),
        ),
        (route, 403, drive_error(403, reason, message)),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            200,
            json!("The plan is to ship in March, and the plan runs on past the cap.").to_string(),
        ),
        (
            "/drive/v3/files?",
            200,
            json!({"files": [google_document(id, name), google_document("1QuarterlyPlanExample0000000", "Quarterly plan")]})
                .to_string(),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");
    let spec = source_spec("drive", "meet = false\nmax_export_bytes = 40\n")?;
    let request = fetch_request(
        &root,
        "drive",
        "drive",
        json!({ "meet": false, "max_export_bytes": 40 }),
    )?;
    let source = source::open(&spec, "drive")?;
    let outcome = run_conformance(source.as_ref(), &request);
    clear_google_environment();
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
        Some(format!("{name} (application/vnd.google-apps.document)"))
    );
    assert!(
        stored("drive:1QuarterlyPlanExample0000000")
            .is_some_and(|text| text.len() <= 40 && text.contains("The plan is to ship")),
        "{:?}",
        outcome.records
    );
    Ok(())
}

#[test]
fn a_drive_export_refused_for_the_caller_ends_the_stream_and_holds_its_cursor() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    // Each refusal says nothing about the file: the project's daily limit is spent, the token
    // lacks the Drive scope, or a proxy answered with its own page. Storing the file as its name
    // would move the cursor past text a later run can export.
    for (case, body) in [
        (
            "dailyLimitExceeded",
            drive_error(403, "dailyLimitExceeded", "Daily Limit Exceeded"),
        ),
        (
            "insufficientPermissions",
            drive_error(
                403,
                "insufficientPermissions",
                "Request had insufficient authentication scopes.",
            ),
        ),
        (
            "a proxy's page",
            "<html><body><h1>403 Forbidden</h1></body></html>".to_owned(),
        ),
    ] {
        let root = scratch("drive-caller-refusal")?;
        let server = FakeGoogle::start_answering(vec![
            (
                "/drive/v3/changes?pageToken=token-1&",
                200,
                json!({
                    "changes": [{"file": google_document("1QuarterlyPlanExample0000000", "Quarterly plan")}],
                    "newStartPageToken": "token-2"
                })
                .to_string(),
            ),
            (
                "/drive/v3/files/1QuarterlyPlanExample0000000/export",
                403,
                body,
            ),
        ])?;
        server.use_in_environment("ya29.drive-test");

        let spec = source_spec("drive", "meet = false\n")?;
        let Request::Fetch(mut fetch) =
            fetch_request(&root, "drive", "drive", json!({ "meet": false }))?
        else {
            anyhow::bail!("fetch_request builds a fetch");
        };
        fetch
            .cursors
            .insert("drive".to_owned(), "token-1".to_owned());
        let request = Request::Fetch(fetch);
        let source = source::open(&spec, "drive")?;
        let outcome = run_conformance(source.as_ref(), &request);

        clear_google_environment();
        remove_scratch(&root)?;

        assert!(outcome.records.is_empty(), "{case}: {:?}", outcome.records);
        let stream = outcome
            .streams
            .get("drive")
            .with_context(|| format!("{case}: the drive stream ended"))?;
        assert_eq!(stream.cursor, None, "{case}");
        assert!(
            stream
                .error
                .as_deref()
                .is_some_and(|error| error.contains("403")
                    && error.contains("drive:1QuarterlyPlanExample0000000")),
            "{case}: {stream:?}"
        );
    }
    Ok(())
}

#[test]
fn a_drive_changes_token_drive_refuses_is_listed_again_from_the_stored_time() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-refused-token")?;
    let refused = refused_page_token();
    let server = FakeGoogle::start_answering(vec![
        ("/drive/v3/changes?pageToken=token-9", 400, refused),
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-10"}).to_string(),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            200,
            json!("The plan is to ship in March.").to_string(),
        ),
        (
            "/drive/v3/files?",
            200,
            json!({"files": [google_document("1QuarterlyPlanExample0000000", "Quarterly plan")]})
                .to_string(),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");

    let spec = source_spec("drive", "meet = false\n")?;
    let request = fetch_from(
        &root,
        "drive",
        json!({ "meet": false }),
        &[("drive", "token-9@2026-10-24T00:00:00Z")],
        "2026-10-25T18:00:00Z",
        24,
    )?;
    let source = source::open(&spec, "drive")?;
    let outcome = run_conformance(source.as_ref(), &request);
    let requests = server.requests()?;

    clear_google_environment();
    remove_scratch(&root)?;

    // The stream recovers on its own: it lists from the time the cursor carries, under a token
    // taken before that listing.
    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    assert!(outcome
        .records
        .iter()
        .any(|record| record.pointer == "drive:1QuarterlyPlanExample0000000"));
    assert_eq!(
        outcome
            .streams
            .get("drive")
            .and_then(|stream| stream.cursor.clone()),
        Some("token-10@2026-10-25T18:00:00Z".to_owned())
    );
    let listing = requests
        .iter()
        .position(|request| request.starts_with("GET /drive/v3/files?"))
        .context("the stream listed Drive")?;
    let token = requests
        .iter()
        .position(|request| request.contains("/drive/v3/changes/startPageToken"))
        .context("the stream took a new token")?;
    assert!(token < listing, "{requests:?}");
    assert!(
        requests
            .get(listing)
            .is_some_and(|request| request.contains("2026-10-24T00%3A00%3A00Z")),
        "{requests:?}"
    );
    Ok(())
}

/// Drive's answer to a changes token it does not accept, as it gave on 2026-10-28 for a
/// malformed one.
fn refused_page_token() -> String {
    json!({"error": {
        "code": 400,
        "message": "Invalid Value",
        "errors": [{
            "message": "Invalid Value",
            "domain": "global",
            "reason": "invalid",
            "location": "pageToken",
            "locationType": "parameter"
        }]
    }})
    .to_string()
}

/// The cursor a fetch proposed for the `drive` stream.
fn drive_cursor(outcome: &SourceOutcome) -> Option<String> {
    outcome
        .streams
        .get("drive")
        .and_then(|stream| stream.cursor.clone())
}

/// Each record a fetch stored, with whether it is context.
fn carried(outcome: &SourceOutcome) -> Vec<(String, bool)> {
    outcome
        .records
        .iter()
        .map(|record| (record.pointer.clone(), record.context))
        .collect()
}

/// A relisting after a refused token takes its token before it lists, so the feed that token
/// opens never names a file changed between the window's end and the listing. Such a file must
/// reach a later window as a record of its own, not as context that no delta shows.
#[test]
fn a_drive_file_changed_after_the_window_during_a_relisting_reaches_the_next_window() -> Result<()>
{
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-relisting-after-window")?;
    let spec = source_spec("drive", "meet = false\n")?;
    let later = google_document_at(
        "1LaterEditExample00000000000",
        "Later edit",
        "2026-10-25T18:30:00Z",
    );
    let export = (
        "/drive/v3/files/1LaterEditExample00000000000/export",
        200,
        json!("Edited after the window ended.").to_string(),
    );

    let server = FakeGoogle::start_answering(vec![
        (
            "/drive/v3/changes?pageToken=token-9",
            400,
            refused_page_token(),
        ),
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-10"}).to_string(),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            200,
            json!("The plan is to ship in March.").to_string(),
        ),
        export.clone(),
        (
            "/drive/v3/files?",
            200,
            json!({"files": [
                google_document("1QuarterlyPlanExample0000000", "Quarterly plan"),
                later.clone()
            ]})
            .to_string(),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");
    let request = fetch_from(
        &root,
        "drive",
        json!({ "meet": false }),
        &[("drive", "token-9@2026-10-24T00:00:00Z")],
        "2026-10-25T18:00:00Z",
        24,
    )?;
    let first = run_conformance(source::open(&spec, "drive")?.as_ref(), &request);
    clear_google_environment();

    let server = FakeGoogle::start_answering(vec![
        export,
        (
            "/drive/v3/files?",
            200,
            json!({"files": [later]}).to_string(),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");
    let first_cursor = drive_cursor(&first).unwrap_or_default();
    let request = fetch_from(
        &root,
        "drive",
        json!({ "meet": false }),
        &[("drive", &first_cursor)],
        "2026-10-25T19:00:00Z",
        24,
    )?;
    let next = run_conformance(source::open(&spec, "drive")?.as_ref(), &request);
    let requests = server.requests()?;
    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!first.has_errors(), "{:#?}", first.streams);
    assert_eq!(
        carried(&first),
        vec![("drive:1QuarterlyPlanExample0000000".to_owned(), false)]
    );
    // The cursor holds at the window end and carries the token taken before the listing.
    assert_eq!(first_cursor, "2026-10-25T18:00:00Z#token-10");

    assert!(!next.has_errors(), "{:#?}", next.streams);
    assert_eq!(
        carried(&next),
        vec![("drive:1LaterEditExample00000000000".to_owned(), false)]
    );
    assert_eq!(
        drive_cursor(&next),
        Some("token-10@2026-10-25T19:00:00Z".to_owned())
    );
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("GET /drive/v3/files?")
                && request.contains("2026-10-25T18%3A00%3A00Z")),
        "{requests:?}"
    );
    Ok(())
}

/// A file or a message dated 2100-01-01: a date this far ahead can only come from a wrong clock,
/// and waiting for the clock to pass it would hold every later change behind it. The window
/// stores it at its end, which the host accepts, and the cursor moves on.
#[test]
fn a_drive_file_dated_in_the_future_is_stored_and_the_cursor_moves() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-future-dated")?;
    let server = FakeGoogle::start(vec![
        (
            "/drive/v3/changes?pageToken=token-1&",
            json!({
                "changes": [
                    {"file": google_document_at("1SkewedClockExample000000000", "Skewed clock", "2100-01-01T00:00:00Z")},
                    {"file": google_document("1QuarterlyPlanExample0000000", "Quarterly plan")}
                ],
                "newStartPageToken": "token-2"
            }),
        ),
        (
            "/drive/v3/files/1SkewedClockExample000000000/export",
            json!("Dated by a wrong clock."),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            json!("The plan is to ship in March."),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");

    let spec = source_spec("drive", "meet = false\n")?;
    let request = fetch_from(
        &root,
        "drive",
        json!({ "meet": false }),
        &[("drive", "token-1@2026-10-24T00:00:00Z")],
        "2026-10-25T18:00:00Z",
        24,
    )?;
    let outcome = run_conformance(source::open(&spec, "drive")?.as_ref(), &request);
    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let window_end = timestamp("2026-10-25T18:00:00Z")?;
    let skewed = outcome
        .records
        .iter()
        .find(|record| record.pointer == "drive:1SkewedClockExample000000000")
        .context("the future-dated file is stored")?;
    assert_eq!((skewed.ts, skewed.context), (window_end, false));
    assert!(outcome
        .records
        .iter()
        .any(|record| record.pointer == "drive:1QuarterlyPlanExample0000000"));
    assert_eq!(
        outcome
            .streams
            .get("drive")
            .and_then(|stream| stream.cursor.clone()),
        Some("token-2@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn a_drive_changes_feed_is_followed_page_by_page_to_its_new_start_token() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("drive-changes-pages")?;
    let pdf = |id: &str| {
        json!({"file": {
            "id": id,
            "name": format!("{id}.pdf"),
            "mimeType": "application/pdf",
            "modifiedTime": "2026-10-25T17:00:00Z"
        }})
    };
    let server = FakeGoogle::start(vec![
        (
            "/drive/v3/changes?pageToken=token-1&",
            json!({"changes": [pdf("1FirstPagePdfExample00000000")], "nextPageToken": "page-2"}),
        ),
        (
            "/drive/v3/changes?pageToken=page-2&",
            json!({"changes": [pdf("1SecondPagePdfExample0000000")], "newStartPageToken": "token-3"}),
        ),
    ])?;
    server.use_in_environment("ya29.drive-test");

    let spec = source_spec("drive", "meet = false\n")?;
    let Request::Fetch(mut fetch) =
        fetch_request(&root, "drive", "drive", json!({ "meet": false }))?
    else {
        anyhow::bail!("fetch_request builds a fetch");
    };
    fetch
        .cursors
        .insert("drive".to_owned(), "token-1".to_owned());
    let request = Request::Fetch(fetch);
    let source = source::open(&spec, "drive")?;
    let outcome = run_conformance(source.as_ref(), &request);

    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    let pointers: Vec<&str> = outcome
        .records
        .iter()
        .map(|record| record.pointer.as_str())
        .collect();
    assert_eq!(
        pointers,
        vec![
            "drive:1FirstPagePdfExample00000000",
            "drive:1SecondPagePdfExample0000000"
        ]
    );
    assert_eq!(
        outcome
            .streams
            .get("drive")
            .and_then(|stream| stream.cursor.clone()),
        Some("token-3@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn a_drive_fetch_declares_verbatim_and_cite_verify_checks_its_quote() -> Result<()> {
    let root = scratch("drive-verbatim")?;
    let tree = root.join("tree");
    let data = root.join("data");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n",
    )?;
    std::fs::write(
        tree.join("decision.md"),
        "---\ntype: decision\nstatus: open\nquote: \"ship in March\"\nsource: \"drive:1QuarterlyPlanExample0000000\"\n---\n",
    )?;
    let server = FakeGoogle::start(vec![
        (
            "/drive/v3/changes/startPageToken",
            json!({"startPageToken": "token-1"}),
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            json!("The plan is to ship in March."),
        ),
        (
            "/drive/v3/files",
            json!({"files": [{
                "id": "1QuarterlyPlanExample0000000",
                "name": "Quarterly plan",
                "mimeType": "application/vnd.google-apps.document",
                "modifiedTime": "2026-10-25T17:00:00Z"
            }]}),
        ),
    ])?;
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;

    let fetched = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory", tree_text, "fetch"])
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

    let verified = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args(["--json", "--memory", tree_text, "cite", "verify"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", &data)
        .output()
        .context("running citation verification")?;
    remove_scratch(&root)?;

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

fn assert_shared_drive_outcome(
    outcome: &SourceOutcome,
    pointer: &str,
    text: &str,
    cursor: &str,
) -> Result<()> {
    assert!(!outcome.has_errors(), "{outcome:?}");
    let [record] = outcome.records.as_slice() else {
        anyhow::bail!("expected one shared-drive document: {outcome:?}");
    };
    assert_eq!(record.pointer, pointer);
    assert_eq!(record.stream, SHARED_DRIVE_STREAM);
    assert!(record.text.contains(text), "{}", record.text);
    assert_eq!(
        outcome
            .streams
            .get(SHARED_DRIVE_STREAM)
            .and_then(|stream| stream.cursor.as_deref()),
        Some(cursor)
    );
    Ok(())
}

fn shared_drive_http_server() -> Result<FakeGoogle> {
    FakeGoogle::start(vec![
        (
            "/drive/v3/changes/startPageToken",
            json!({"startPageToken": "shared-start"}),
        ),
        (
            "/drive/v3/changes?",
            json!({
                "changes": [{"file": google_document("1OrchardChangedExample00000", "Revised orchard plan")}],
                "newStartPageToken": "shared-next"
            }),
        ),
        (
            "/drive/v3/files/1OrchardFirstExample0000000/export",
            json!("The orchard meeting transcript."),
        ),
        (
            "/drive/v3/files/1OrchardChangedExample00000/export",
            json!("The revised orchard plan."),
        ),
        (
            "/drive/v3/files?",
            json!({"files": [
                google_document("1OrchardFirstExample0000000", "Orchard meeting")
            ]}),
        ),
    ])
}

#[test]
fn a_configured_shared_drive_is_listed_then_followed_with_its_own_http_cursor() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("shared-drive-http")?;
    let server = shared_drive_http_server()?;
    server.use_in_environment("ya29.drive-test");
    let spec = source_spec(
        "drive",
        &format!("changes = false\nmeet = false\nshared_drives = [\"{SHARED_DRIVE}\"]\n"),
    )?;
    let config = json!({ "changes": false, "meet": false, "shared_drives": [SHARED_DRIVE] });
    let source = source::open(&spec, "drive")?;
    let request = fetch_request(&root, "drive", "drive", config.clone())?;
    let first = run_conformance(source.as_ref(), &request);
    let first_calls = server.requests()?.len();
    let cursor = first
        .streams
        .get(SHARED_DRIVE_STREAM)
        .and_then(|stream| stream.cursor.clone())
        .unwrap_or_default();
    let request = fetch_from(
        &root,
        "drive",
        config,
        &[(SHARED_DRIVE_STREAM, &cursor)],
        "2026-10-25T19:00:00Z",
        24,
    )?;
    let later = run_conformance(source.as_ref(), &request);
    let requests = server.requests()?;
    clear_google_environment();
    remove_scratch(&root)?;

    assert_shared_drive_outcome(
        &first,
        "drive:1OrchardFirstExample0000000",
        "The orchard meeting transcript.",
        "shared-start@2026-10-25T18:00:00Z",
    )?;
    assert_shared_drive_outcome(
        &later,
        "drive:1OrchardChangedExample00000",
        "The revised orchard plan.",
        "shared-next@2026-10-25T19:00:00Z",
    )?;
    let (first_requests, later_requests) = requests
        .split_at_checked(first_calls)
        .context("the recording holds both fetches")?;
    let drive_id = format!("driveId={SHARED_DRIVE}");
    let start = first_requests
        .iter()
        .find(|request| request.contains("/changes/startPageToken"))
        .context("the shared drive took a start token")?;
    assert!(start.contains(&drive_id), "{start}");
    let listing = first_requests
        .iter()
        .find(|request| request.contains("/drive/v3/files?"))
        .context("the shared drive listed its files")?;
    assert!(listing.contains("corpora=drive"), "{listing}");
    assert!(listing.contains(&drive_id), "{listing}");
    let changes = later_requests
        .iter()
        .find(|request| request.contains("/drive/v3/changes?"))
        .context("the later fetch followed changes")?;
    assert!(changes.contains(&drive_id), "{changes}");
    assert!(changes.contains("pageToken=shared-start"), "{changes}");
    assert!(
        !later_requests
            .iter()
            .any(|request| request.contains("/changes/startPageToken")
                || request.contains("/drive/v3/files?")),
        "{requests:?}"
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
    /// Every request the fake Google API answered, as `GET /path?query`.
    requests: Vec<String>,
}

/// Runs a text-mode `ctx fetch` of one Drive source, with `meet = false` and `settings`, against
/// `routes`, for the window that ends at 2026-10-25T18:00:00Z, then `ctx --json resolve` of
/// `pointers` on the data the fetch wrote.
fn fetch_then_resolve(
    label: &str,
    routes: Vec<Route>,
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
    let server = FakeGoogle::start_answering(routes)?;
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
    let requests = server.requests();
    remove_scratch(&root)?;
    Ok(FetchedThenResolved {
        fetched: fetched.context("running the Drive fetch")?,
        resolved: resolved.context("running the resolve")?,
        requests: requests?,
    })
}

/// A plain-text file the listing names is downloaded (`alt=media`) and stored as its text, so
/// `ctx resolve` answers that text. A text file Drive names longer than `max_export_bytes` is not
/// downloaded: it is stored by name and type, and the fetch's log carries one warning line that
/// names it. Neither is exported.
#[test]
fn a_text_file_is_downloaded_stored_and_resolved() -> Result<()> {
    let transcript = "Ada: we ship in March.\nGrace: agreed, March it is.";
    let uploaded = |id: &str, name: &str, size: usize| {
        json!({
            "id": id,
            "name": name,
            "mimeType": "text/plain",
            "modifiedTime": "2026-10-25T17:00:00Z",
            "size": size.to_string()
        })
    };
    let routes = vec![
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-1"}).to_string(),
        ),
        (
            "/drive/v3/files/1WeeklySyncOriginalTextExampl?alt=media",
            200,
            transcript.to_owned(),
        ),
        (
            "/drive/v3/files?",
            200,
            json!({"files": [
                uploaded(TEXT_FILE, "Weekly sync 2026-10-25_original.txt", transcript.len()),
                uploaded(LONG_TEXT_FILE, "Long sync 2026-10-25_original.txt", 65),
            ]})
            .to_string(),
        ),
    ];
    let text_pointer = format!("drive:{TEXT_FILE}");
    let long_pointer = format!("drive:{LONG_TEXT_FILE}");
    let FetchedThenResolved {
        fetched,
        resolved,
        requests,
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
    let downloads: Vec<&String> = requests
        .iter()
        .filter(|request| request.contains("alt=media"))
        .collect();
    assert_eq!(downloads.len(), 1, "{requests:?}");
    assert!(
        downloads
            .iter()
            .all(|request| request
                .starts_with(&format!("GET /drive/v3/files/{TEXT_FILE}?alt=media"))),
        "{requests:?}"
    );
    assert!(
        !requests.iter().any(|request| request.contains("/export")),
        "{requests:?}"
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

/// The routes of [`a_text_file_drive_will_not_download_moves_the_cursor_on_every_run`]: a
/// listing, then a changes feed, that name a text file Drive refuses to download with `403
/// cannotDownloadFile`, beside a Google document.
fn cannot_download_routes() -> Vec<Route> {
    let refusal = json!({"error": {
        "code": 403,
        "errors": [{"domain": "global", "reason": "cannotDownloadFile",
            "message": "This file cannot be downloaded by the user."}],
        "message": "This file cannot be downloaded by the user."
    }})
    .to_string();
    let chat = |modified: &str| {
        json!({
            "id": TEXT_FILE,
            "name": "Weekly sync - Chat",
            "mimeType": "text/plain",
            "modifiedTime": modified,
            "size": "64"
        })
    };
    vec![
        (
            "/drive/v3/changes/startPageToken",
            200,
            json!({"startPageToken": "token-1"}).to_string(),
        ),
        (
            "/drive/v3/changes?pageToken=token-1&",
            200,
            json!({
                "changes": [
                    {"fileId": TEXT_FILE, "file": chat("2026-10-25T18:30:00Z")},
                    {"fileId": "1QuarterlyPlanExample0000000",
                     "file": google_document_at("1QuarterlyPlanExample0000000", "Quarterly plan", "2026-10-25T18:30:00Z")}
                ],
                "newStartPageToken": "token-2"
            })
            .to_string(),
        ),
        (
            "/drive/v3/files/1WeeklySyncOriginalTextExampl?alt=media",
            403,
            refusal,
        ),
        (
            "/drive/v3/files/1QuarterlyPlanExample0000000/export",
            200,
            json!("The plan is to ship in March.").to_string(),
        ),
        (
            "/drive/v3/files?",
            200,
            json!({"files": [
                chat("2026-10-25T17:00:00Z"),
                google_document("1QuarterlyPlanExample0000000", "Quarterly plan"),
            ]})
            .to_string(),
        ),
    ]
}

/// A text file Drive will not let the caller download, `403 cannotDownloadFile` (its owner, a
/// shared drive's rule or a data loss prevention rule turned download off, or it is one of Meet's
/// chat files), is stored by name and type with a warning, and the stream's cursor moves past it:
/// on the first fetch, which lists it, and on the next, whose changes feed names it again beside
/// a Google document.
#[test]
fn a_text_file_drive_will_not_download_moves_the_cursor_on_every_run() -> Result<()> {
    let routes = cannot_download_routes();
    let root = scratch("drive-text-cannot-download")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"drive\"\nkind = \"drive\"\nmeet = false\n",
    )?;
    let server = FakeGoogle::start_answering(routes)?;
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

    for (run, fetched, cursor) in [
        ("first", first?, "token-1@2026-10-25T18:00:00Z"),
        ("second", second?, "token-2@2026-10-25T19:00:00Z"),
    ] {
        let log = String::from_utf8(fetched.stdout)?;
        assert!(
            fetched.status.success(),
            "{run}: {log}{}",
            String::from_utf8_lossy(&fetched.stderr)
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
