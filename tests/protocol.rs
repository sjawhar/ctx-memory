//! The server and the remote client share one set of routes and JSON bodies. Each body is
//! pinned here against the bytes the code before the shared module wrote, so a client and a
//! server on either side of that change still understand each other.

use anyhow::Result;
use chrono::{TimeZone, Utc};
use ctx_memory::ledger::{Entry, Outcome};
use ctx_memory::marker::{Marker, Page, PageMessage};
use ctx_memory::protocol::{
    sha256_hex, Captured, ChangeRequest, CommandRequest, Committed, DeleteFile, DeleteRequest,
    Draft, Finding, MarkerRequest, MarkerResponse, PageRequest, PageResponse, PutBatchRequest,
    PutRequest, RecordFile, Refused, Stale, StampedChange, ThreadStamp, CHANGED_SINCE,
    CHANGE_ROUTE, COMMAND_ROUTE, DEADLINE_HEADER, DELETE_ROUTE, GUARDED_SINCE, HEALTH_ROUTE,
    LEDGER_SINCE, MARKER_ROUTE, NAMED_SINCE, OPEN_KIND_SINCE, PAGED_SINCE, PAGE_ROUTE,
    PROTOCOL_ROUTE, PUT_BATCH_ROUTE, PUT_ROUTE, READY_ROUTE, REVISIT_SINCE, SCOPES_SINCE,
    STALE_RECORD, VERSION, VERSION_HEADER,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;

/// Asserts `value` writes exactly `old`, the bytes the route carried before, and reads back to
/// a value that writes them again.
fn same_bytes<T>(value: &T, old: &str) -> Result<()>
where
    T: DeserializeOwned + Serialize,
{
    let written = serde_json::to_string(value)?;
    assert_eq!(written, old);
    let read: T = serde_json::from_str(&written)?;
    assert_eq!(serde_json::to_string(&read)?, old);
    Ok(())
}

fn draft() -> Draft {
    Draft {
        path: "decisions/draft.md".to_owned(),
        content: "---\ntype: decision\n---\nA draft.\n".to_owned(),
    }
}

fn finding() -> Finding {
    Finding {
        kind: "quote".to_owned(),
        path: "decisions/renewal.md".to_owned(),
        detail: "slack:C1/1.2 — the quote is not in the source".to_owned(),
    }
}

fn marker() -> Result<Marker> {
    Ok(Marker {
        version: 1,
        window: "20261028T000000Z-0001".to_owned(),
        advanced_at: Utc
            .with_ymd_and_hms(2026, 10, 28, 1, 2, 3)
            .single()
            .ok_or_else(|| anyhow::anyhow!("no such time"))?,
        by: "ada@example.com (session-7)".to_owned(),
    })
}

#[test]
fn the_routes_are_the_paths_the_server_has_always_answered() {
    assert_eq!(COMMAND_ROUTE, "/v1/command");
    assert_eq!(PUT_ROUTE, "/v1/records/put");
    assert_eq!(DELETE_ROUTE, "/v1/records/delete");
    assert_eq!(MARKER_ROUTE, "/v1/marker/advance");
}

/// The protocol version, its header and its probe are what a client and a server of another
/// release read, so they are pinned: paging is refused a client older than protocol 1. A
/// release that bumps the version changes these lines and the wire pins in tests/server.rs and
/// tests/remote.rs.
#[test]
fn the_protocol_version_and_where_it_travels_are_pinned() {
    assert_eq!(PAGED_SINCE, 1);
    assert_eq!(VERSION_HEADER, "X-Ctx-Protocol");
    assert_eq!(HEALTH_ROUTE, "/healthz");
}

/// Protocol 2 is the record put guard: a client sends `expect_sha256` only to a server of
/// protocol 2 or later, since an older one would write the record without checking it. Protocol
/// 3 adds one change, `/v1/records/change`, which a client sends only to a server of protocol 3
/// or later, since an older one has no such route. Protocol 4 adds `ctx dossier --named` and
/// `ctx open --kind meeting`, flags a server of protocol 3 refuses, so a client sends each only
/// to a server of protocol 4 or later. Protocol 5 names each agent's and bot's `author_kind` in
/// the answers, so an entry without it is neither, which a server of protocol 4 does not make
/// true: the ingest runner, whose `ctx` speaks 5, starts no session against one. Protocol 6 adds
/// the thread ledger: a change may carry the stamp of the thread that made it, and `thread
/// --unit` reads a thread's unit. A client sends either only to a server of protocol 6 or later,
/// since a server of protocol 5 would write the change and no entry, and refuse `--unit`.
/// Protocol 7 adds what `ctx settle`'s revisit judge reads: `ctx open --kind standing`, and
/// `since` and `later` on a context read, which a server of protocol 6 refuses or reads past, so
/// the judge asks only a server of protocol 7 or later. Protocol 8 answers a record's three reads
/// in one, `scopes` on a context read, which a server of protocol 7 refuses, so the judge asks
/// that server for each read.
#[test]
fn the_protocol_is_8_since_the_one_read_of_a_record() {
    assert_eq!(VERSION, 8);
    assert_eq!(GUARDED_SINCE, 2);
    assert_eq!(CHANGED_SINCE, 3);
    assert_eq!(NAMED_SINCE, 4);
    assert_eq!(OPEN_KIND_SINCE, 4);
    assert_eq!(LEDGER_SINCE, 6);
    assert_eq!(REVISIT_SINCE, 7);
    assert_eq!(SCOPES_SINCE, 8);
    assert_eq!(CHANGE_ROUTE, "/v1/records/change");
    assert_eq!(DEADLINE_HEADER, "X-Ctx-Deadline-Ms");
}

fn ledger_entry() -> Result<Entry> {
    Ok(Entry {
        version: 1,
        thread_key: "slack:C1/1.2".to_owned(),
        thread_version: "tv".to_owned(),
        extractor_version: "xv".to_owned(),
        covered_through: "20261028T000000Z-0001".to_owned(),
        outcome: Outcome::Written,
        commit: Some("c0ffee".to_owned()),
        reason: None,
        by: "ada@example.com (s)".to_owned(),
        at: Utc
            .with_ymd_and_hms(2026, 10, 28, 1, 2, 3)
            .single()
            .ok_or_else(|| anyhow::anyhow!("no such time"))?,
    })
}

/// A change stamped with its thread carries the stamp under `thread`, its keys sorted, with
/// `covered_through` and `reason` only when given; an unstamped change keeps the bytes protocol 3
/// sent.
#[test]
fn a_stamped_change_request_keeps_its_bytes() -> Result<()> {
    let old = r#"{"deletes":[],"puts":[],"session":"s","thread":{"extractor":"xv","key":"slack:C1/1.2","outcome":"released","reason":"passed by hand","version":"tv"}}"#;
    same_bytes(
        &ChangeRequest {
            deletes: Vec::new(),
            puts: Vec::new(),
            session: Some("s".to_owned()),
            thread: Some(ThreadStamp {
                covered_through: None,
                extractor: "xv".to_owned(),
                key: "slack:C1/1.2".to_owned(),
                outcome: Outcome::Released,
                reason: Some("passed by hand".to_owned()),
                version: "tv".to_owned(),
            }),
        },
        old,
    )?;
    let bare: ChangeRequest = serde_json::from_str(r#"{"deletes":[],"puts":[]}"#)?;
    assert!(bare.thread.is_none());
    Ok(())
}

/// The answer to a stamped change names the entry the server wrote, in the order the ledger file
/// keeps it, beside the commit and its changes when it committed.
#[test]
fn a_stamped_change_answer_keeps_its_bytes() -> Result<()> {
    let old = r#"{"commit":"c0ffee","ledger":{"version":1,"thread_key":"slack:C1/1.2","thread_version":"tv","extractor_version":"xv","covered_through":"20261028T000000Z-0001","outcome":"written","commit":"c0ffee","reason":null,"by":"ada@example.com (s)","at":"2026-10-28T01:02:03Z"}}"#;
    same_bytes(
        &StampedChange {
            commit: Some("c0ffee".to_owned()),
            changes: Vec::new(),
            ledger: ledger_entry()?,
        },
        old,
    )?;
    let unchanged: StampedChange = serde_json::from_str(
        r#"{"ledger":{"version":1,"thread_key":"k","thread_version":"tv","extractor_version":"xv","covered_through":"20261028T000000Z-0001","outcome":"unchanged","commit":null,"reason":null,"by":"b","at":"2026-10-28T01:02:03Z"}}"#,
    )?;
    assert_eq!(unchanged.commit, None);
    assert_eq!(unchanged.ledger.outcome, Outcome::Unchanged);
    Ok(())
}

/// A change keeps its bytes: each delete with its hash and path, each put as a batch's record,
/// and the session; one with no session reads as none.
#[test]
fn a_change_request_keeps_its_bytes() -> Result<()> {
    let hash = sha256_hex(b"the record");
    let old = json!({
        "deletes": [{"expect_sha256": hash, "path": "decisions/gone.md"}],
        "puts": [{"path": "projects/p.md", "content": "body", "expect_sha256": hash}],
        "session": "session-7",
    })
    .to_string();
    same_bytes(
        &ChangeRequest {
            deletes: vec![DeleteFile {
                expect_sha256: hash.clone(),
                path: "decisions/gone.md".to_owned(),
            }],
            puts: vec![RecordFile {
                path: "projects/p.md".to_owned(),
                content: "body".to_owned(),
                expect_sha256: Some(hash.clone()),
            }],
            session: Some("session-7".to_owned()),
            thread: None,
        },
        &old,
    )?;
    let bare: ChangeRequest = serde_json::from_str(r#"{"deletes":[],"puts":[]}"#)?;
    assert_eq!(bare.session, None);
    Ok(())
}

/// A put carries `expect_sha256` only when its writer names one, so an unguarded put keeps the
/// bytes a protocol 1 client sends.
#[test]
fn a_put_body_carries_expect_sha256_only_when_given() -> Result<()> {
    same_bytes(
        &PutRequest {
            content: "x".to_owned(),
            expect_sha256: None,
            path: "p".to_owned(),
            session: None,
        },
        r#"{"content":"x","path":"p","session":null}"#,
    )?;
    same_bytes(
        &PutRequest {
            content: "x".to_owned(),
            expect_sha256: Some("absent".to_owned()),
            path: "p".to_owned(),
            session: Some("s".to_owned()),
        },
        r#"{"content":"x","expect_sha256":"absent","path":"p","session":"s"}"#,
    )?;
    same_bytes(
        &RecordFile {
            content: "x".to_owned(),
            expect_sha256: Some("absent".to_owned()),
            path: "p".to_owned(),
        },
        r#"{"content":"x","expect_sha256":"absent","path":"p"}"#,
    )
}

/// The answer to a stale put: `409` with this body, whose code a client tells apart from any
/// other `409`.
#[test]
fn a_stale_answer_keeps_its_bytes() -> Result<()> {
    assert_eq!(STALE_RECORD, "stale_record");
    same_bytes(
        &Stale {
            code: STALE_RECORD.to_owned(),
            error: "stale_record: decisions/g.md changed".to_owned(),
            paths: vec!["decisions/g.md".to_owned()],
        },
        r#"{"code":"stale_record","error":"stale_record: decisions/g.md changed","paths":["decisions/g.md"]}"#,
    )
}

/// The one hash the server checks, `record show` and `open` print and a writer sends back:
/// lowercase hexadecimal SHA-256 of the record's bytes.
#[test]
fn the_record_hash_is_lowercase_hex_sha256() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

/// The protocol route is newer than the version: a client of another release asks it first and
/// reads the server's version there, so its path is pinned. It must not end in `z`: on a
/// `run.app` URL Cloud Run's front end answers such a path itself, as it answers `/healthz`,
/// and the server never sees the request.
#[test]
fn the_protocol_route_is_pinned_and_is_a_path_cloud_run_passes_on() {
    assert_eq!(PROTOCOL_ROUTE, "/v1/protocol");
    assert!(!PROTOCOL_ROUTE.ends_with('z'));
    assert!(!PROTOCOL_ROUTE.starts_with("/_ah/"));
}

/// The ready route is what a deployment's startup probe asks, so its path is pinned, and it must
/// reach the server on Cloud Run as the protocol route does: no `z` at its end, and outside
/// `/_ah/`.
#[test]
fn the_ready_route_is_pinned_and_is_a_path_cloud_run_passes_on() {
    assert_eq!(READY_ROUTE, "/v1/ready");
    assert!(!READY_ROUTE.ends_with('z'));
    assert!(!READY_ROUTE.starts_with("/_ah/"));
}

/// The batch route is newer than the shared module: its path and body are pinned so a client
/// and a server of different releases agree on them.
#[test]
fn a_batch_put_request_keeps_its_route_and_bytes() -> Result<()> {
    assert_eq!(PUT_BATCH_ROUTE, "/v1/records/put-batch");
    same_bytes(
        &PutBatchRequest {
            records: vec![
                RecordFile {
                    path: "decisions/a.md".to_owned(),
                    content: "A".to_owned(),
                    expect_sha256: None,
                },
                RecordFile {
                    path: "decisions/b.md".to_owned(),
                    content: "B".to_owned(),
                    expect_sha256: None,
                },
            ],
            session: Some("session-7".to_owned()),
        },
        r#"{"records":[{"content":"A","path":"decisions/a.md"},{"content":"B","path":"decisions/b.md"}],"session":"session-7"}"#,
    )?;
    let bare: PutBatchRequest = serde_json::from_str(r#"{"records":[]}"#)?;
    assert!(bare.records.is_empty() && bare.session.is_none());
    Ok(())
}

/// The page route is newer than the shared module: its path, its body and its answer are
/// pinned so a client and a server of different releases agree on them. An older server has no
/// such route and answers 404, so an older server never takes a page for a marker move.
#[test]
fn a_page_record_keeps_its_route_and_bytes() -> Result<()> {
    assert_eq!(PAGE_ROUTE, "/v1/marker/page");
    same_bytes(
        &PageRequest {
            ends_at: "slack:C0EXAMPLE01/1700000000.000200".to_owned(),
            session: Some("session-7".to_owned()),
            window: "20261028T000000Z-0001".to_owned(),
        },
        r#"{"ends_at":"slack:C0EXAMPLE01/1700000000.000200","session":"session-7","window":"20261028T000000Z-0001"}"#,
    )?;
    let bare: PageRequest = serde_json::from_str(r#"{"window":"w","ends_at":"echo:a"}"#)?;
    assert_eq!(bare.session, None);
    let at = Utc
        .with_ymd_and_hms(2026, 10, 28, 1, 2, 3)
        .single()
        .ok_or_else(|| anyhow::anyhow!("no such time"))?;
    same_bytes(
        &PageResponse {
            page: Page {
                version: 1,
                window: "20261028T000000Z-0001".to_owned(),
                worked: 200,
                last: PageMessage {
                    ts: at,
                    pointer: "slack:C0EXAMPLE01/1700000000.000200".to_owned(),
                },
                recorded_at: at,
                by: "ada@example.com (session-7)".to_owned(),
            },
        },
        r#"{"page":{"version":1,"window":"20261028T000000Z-0001","worked":200,"last":{"ts":"2026-10-28T01:02:03Z","pointer":"slack:C0EXAMPLE01/1700000000.000200"},"recorded_at":"2026-10-28T01:02:03Z","by":"ada@example.com (session-7)"}}"#,
    )?;
    Ok(())
}

/// The client wrote `json!({ "argv": argv, "drafts": drafts })`.
#[test]
fn a_command_request_keeps_its_bytes() -> Result<()> {
    let argv = vec!["cite".to_owned(), "verify".to_owned(), "x.md".to_owned()];
    let drafts = vec![draft()];
    let old = json!({ "argv": argv, "drafts": drafts }).to_string();
    same_bytes(&CommandRequest { argv, drafts }, &old)?;
    // A caller that sends no drafts is still understood.
    let bare: CommandRequest = serde_json::from_str(r#"{"argv":["rules"]}"#)?;
    assert!(bare.drafts.is_empty());
    Ok(())
}

/// A draft travels inside a command request, which the client built as a JSON value.
#[test]
fn a_draft_keeps_its_bytes() -> Result<()> {
    let old = json!({ "path": draft().path, "content": draft().content }).to_string();
    same_bytes(&draft(), &old)
}

/// The server answered with the typed `Captured` itself.
#[test]
fn a_captured_run_keeps_its_bytes() -> Result<()> {
    same_bytes(
        &Captured {
            stdout: "checked 1\n".to_owned(),
            stderr: "warning: \u{1b}\n".to_owned(),
            exit_code: 1,
        },
        r#"{"stdout":"checked 1\n","stderr":"warning: \u001b\n","exit_code":1}"#,
    )
}

/// The client wrote `json!({ "path": path, "content": content, "session": session })`.
#[test]
fn a_put_request_keeps_its_bytes() -> Result<()> {
    let (path, content, session) = ("decisions/renewal.md", "body", "session-7");
    let old = json!({ "path": path, "content": content, "session": session }).to_string();
    same_bytes(
        &PutRequest {
            path: path.to_owned(),
            content: content.to_owned(),
            expect_sha256: None,
            session: Some(session.to_owned()),
        },
        &old,
    )?;
    let bare: PutRequest = serde_json::from_str(r#"{"path":"a.md","content":"b"}"#)?;
    assert_eq!(bare.session, None);
    assert_eq!(bare.expect_sha256, None);
    Ok(())
}

/// The client wrote `json!({ "path": path, "session": session })`.
#[test]
fn a_delete_request_keeps_its_bytes() -> Result<()> {
    let (path, session) = ("decisions/renewal.md", "session-7");
    let old = json!({ "path": path, "session": session }).to_string();
    same_bytes(
        &DeleteRequest {
            path: path.to_owned(),
            session: Some(session.to_owned()),
        },
        &old,
    )?;
    let bare: DeleteRequest = serde_json::from_str(r#"{"path":"a.md"}"#)?;
    assert_eq!(bare.session, None);
    Ok(())
}

/// The client wrote `json!({ "window": window, "session": session })`.
#[test]
fn a_marker_request_keeps_its_bytes() -> Result<()> {
    let (window, session) = ("20261028T000000Z-0001", "session-7");
    let old = json!({ "window": window, "session": session }).to_string();
    same_bytes(
        &MarkerRequest {
            window: window.to_owned(),
            session: Some(session.to_owned()),
        },
        &old,
    )?;
    let bare: MarkerRequest = serde_json::from_str(r#"{"window":"w"}"#)?;
    assert_eq!(bare.session, None);
    Ok(())
}

/// A finding travels inside a refusal, which the server built as a JSON value.
#[test]
fn a_finding_keeps_its_bytes() -> Result<()> {
    let found = finding();
    let old = json!({ "kind": found.kind, "path": found.path, "detail": found.detail }).to_string();
    same_bytes(&finding(), &old)
}

/// The server answered `json!({ "commit": commit })`.
#[test]
fn a_committed_write_keeps_its_bytes() -> Result<()> {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let old = json!({ "commit": commit }).to_string();
    same_bytes(
        &Committed {
            commit: commit.to_owned(),
            changes: Vec::new(),
        },
        &old,
    )
}

/// The server answered `json!({ "findings": findings })`.
#[test]
fn a_refused_write_keeps_its_bytes() -> Result<()> {
    let findings = vec![finding(), finding()];
    let old = json!({ "findings": findings }).to_string();
    same_bytes(&Refused { findings }, &old)
}

/// The server answered `json!({ "marker": marker })`, which sorts the marker's keys; the marker
/// file keeps the marker's own order.
#[test]
fn a_marker_answer_keeps_its_bytes() -> Result<()> {
    let old = json!({ "marker": marker()? }).to_string();
    same_bytes(&MarkerResponse { marker: marker()? }, &old)?;
    assert_eq!(
        old,
        r#"{"marker":{"advanced_at":"2026-10-28T01:02:03Z","by":"ada@example.com (session-7)","version":1,"window":"20261028T000000Z-0001"}}"#
    );
    assert!(serde_json::to_string(&marker()?)?.starts_with(r#"{"version":1,"window":"#));
    Ok(())
}
