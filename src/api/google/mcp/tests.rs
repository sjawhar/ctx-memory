use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::Sha256;

use super::*;
use crate::api::google::fake_google::{daily_limit_error, FakeGoogle, McpReply, McpRoute};
use crate::api::google::usage::tests::file as usage_file;

/// A clock a test moves, in seconds since the epoch.
#[derive(Clone)]
struct Clock(Arc<AtomicI64>);

impl Clock {
    fn at(time: &str) -> Result<Self> {
        Ok(Self(Arc::new(AtomicI64::new(seconds(time)?))))
    }

    fn set(&self, time: &str) -> Result<()> {
        self.0.store(seconds(time)?, Ordering::Relaxed);
        Ok(())
    }

    fn reader(&self) -> impl Fn() -> DateTime<Utc> + Send + Sync + 'static {
        let seconds = Arc::clone(&self.0);
        move || DateTime::from_timestamp(seconds.load(Ordering::Relaxed), 0).unwrap_or_default()
    }
}

fn seconds(time: &str) -> Result<i64> {
    Ok(DateTime::parse_from_rfc3339(time)?.timestamp())
}

/// A client of `product`'s server on `server`, counting as the credential `fingerprint` for the
/// source `source` in `dir`.
fn client(
    server: &FakeGoogle,
    product: Product,
    fingerprint: &str,
    dir: &Path,
    source: &str,
    clock: &Clock,
) -> Mcp {
    Mcp::for_test(
        product,
        server.base(),
        "ya29.test",
        fingerprint,
        Usage::new(dir.to_path_buf(), source.to_owned()),
        clock.reader(),
    )
}

/// A call is one JSON-RPC `tools/call` POST to the product's path, with the bearer, the JSON
/// content type, both answer types accepted, the protocol version, and the method and the tool
/// (`Mcp-Method`, `Mcp-Name`, which Google refuses a call without) in its headers, and the
/// protocol version, the client's name and version and the form capability in its own `_meta`;
/// the answer is the result's `structuredContent`.
#[test]
fn a_call_is_a_json_rpc_post_with_its_headers_and_its_meta() -> Result<()> {
    let message = json!({"id": "m1", "subject": "Plan", "plaintextBody": "Ship it."});
    let server = FakeGoogle::start_mcp(vec![McpRoute::new(
        "gmail",
        "get_message",
        McpReply::Structured(message.clone()),
    )])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Gmail,
        "0123456789ab",
        dir.path(),
        "gmail",
        &clock,
    );

    let answer = mcp.call(
        "get_message",
        json!({"messageId": "m1", "messageFormat": "PLAIN_TEXT"}),
    )?;
    let calls = server.mcp_calls()?;

    assert_eq!(answer, message);
    assert_eq!(server.requests()?, ["POST /gmailmcp/mcp/v1"]);
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one call was expected: {calls:?}"));
    };
    assert_eq!(call.product, "gmail");
    assert_eq!(call.bearer.as_deref(), Some("ya29.test"));
    assert_eq!(
        call.request,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_message",
                "arguments": {"messageId": "m1", "messageFormat": "PLAIN_TEXT"},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "ctx-memory",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}
                }
            }
        })
    );
    for (name, value) in [
        ("authorization", "Bearer ya29.test"),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "get_message"),
    ] {
        assert_eq!(
            call.headers.get(name).map(String::as_str),
            Some(value),
            "{name}"
        );
    }
    Ok(())
}

/// An answer as Server-Sent Events is read from its `data:` lines, a notification before the
/// response passed over, and is the response to the request's own id, call after call.
/// Control: the same reply as JSON answers the same.
#[test]
fn an_answer_as_server_sent_events_is_the_response_to_the_request() -> Result<()> {
    let event = json!({"id": "e1", "summary": "Planning"});
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "calendar",
            "get_event",
            McpReply::Structured(event.clone()).events(),
        ),
        McpRoute::new(
            "calendar",
            "list_events",
            McpReply::Structured(json!({"events": []})),
        ),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Calendar,
        "0123456789ab",
        dir.path(),
        "calendar",
        &clock,
    );

    let first = mcp.call("get_event", json!({"eventId": "e1"}))?;
    let json_answer = mcp.call("list_events", json!({"calendarId": "primary"}))?;
    let third = mcp.call("get_event", json!({"eventId": "e1"}))?;
    let ids: Vec<Value> = server
        .mcp_calls()?
        .iter()
        .map(|call| call.request.get("id").cloned().unwrap_or_default())
        .collect();

    assert_eq!(first, event);
    assert_eq!(third, event);
    assert_eq!(json_answer, json!({"events": []}));
    assert_eq!(ids, [json!(1), json!(2), json!(3)]);
    Ok(())
}

/// A result with `structuredContent` answers it, whatever its text says; one without answers the
/// JSON of its first content item's text, and an empty text answers `{}`, which Google says means
/// no items.
#[test]
fn structured_content_comes_first_and_text_is_read_as_json() -> Result<()> {
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "drive",
            "get_file_metadata",
            McpReply::Result(json!({
                "resultType": "complete",
                "content": [{"type": "text", "text": "{\"from\": \"text\"}"}],
                "structuredContent": {"from": "structuredContent"}
            })),
        ),
        McpRoute::new("drive", "search_files", McpReply::Text(String::new()))
            .when(|arguments| arguments.get("query") == Some(&json!("none"))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Text("{\"files\": [{\"id\": \"a\"}]}".to_owned()),
        ),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Drive,
        "0123456789ab",
        dir.path(),
        "drive",
        &clock,
    );

    assert_eq!(
        mcp.call("get_file_metadata", json!({"fileId": "a"}))?,
        json!({"from": "structuredContent"})
    );
    assert_eq!(
        mcp.call("search_files", json!({"query": "trashed = false"}))?,
        json!({"files": [{"id": "a"}]})
    );
    assert_eq!(
        mcp.call("search_files", json!({"query": "none"}))?,
        json!({})
    );
    Ok(())
}

/// A call Google holds for a person's approval fails, naming the tool and Google's question: the
/// request's message, or the title its schema asks with when it has none.
#[test]
fn a_call_held_for_approval_names_the_tool_and_googles_question() -> Result<()> {
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "gmail",
            "get_thread",
            McpReply::InputRequired("**Read** the thread with ada@example.com".to_owned()),
        ),
        McpRoute::new(
            "gmail",
            "get_message",
            McpReply::Result(json!({
                "resultType": "input_required",
                "inputRequests": {"approval_choice": {
                    "method": "elicitation/create",
                    "params": {"mode": "form", "requestedSchema": {
                        "type": "object",
                        "properties": {"approval_choice": {
                            "type": "string",
                            "title": "Allow ctx-memory to use get_message?"
                        }}
                    }}
                }}
            })),
        ),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Gmail,
        "0123456789ab",
        dir.path(),
        "gmail",
        &clock,
    );

    let held = mcp
        .call("get_thread", json!({"threadId": "t1"}))
        .err()
        .context("a call held for approval succeeded")?
        .to_string();
    let titled = mcp
        .call("get_message", json!({"messageId": "m1"}))
        .err()
        .context("a call held for approval succeeded")?
        .to_string();

    assert_eq!(
        held,
        "Google asked for a person's approval of get_thread, and ctx answers no prompt: \
         **Read** the thread with ada@example.com"
    );
    assert_eq!(
        titled,
        "Google asked for a person's approval of get_message, and ctx answers no prompt: \
         Allow ctx-memory to use get_message?"
    );
    Ok(())
}

/// A JSON-RPC error, such as the `-32021` Google answers a client that declares no form
/// capability, fails the call with the tool, the code and Google's message, as JSON or as
/// events.
#[test]
fn a_json_rpc_error_names_the_tool_its_code_and_message() -> Result<()> {
    let refusal = McpReply::RpcError {
        code: -32021,
        message: "Action could not be completed. This action requires user confirmation, which \
                  this client does not support."
            .to_owned(),
        data: Some(json!({"requiredCapabilities": {"elicitation": {"form": {}}}})),
    };
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new("drive", "search_files", refusal.clone()),
        McpRoute::new("drive", "read_file_content", refusal.events()),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Drive,
        "0123456789ab",
        dir.path(),
        "drive",
        &clock,
    );

    for tool in ["search_files", "read_file_content"] {
        let error = mcp
            .call(tool, json!({}))
            .err()
            .with_context(|| format!("{tool} succeeded"))?;
        assert_eq!(
            error.to_string(),
            format!(
                "Google's Drive MCP server refused {tool}: JSON-RPC error -32021: Action could \
                 not be completed. This action requires user confirmation, which this client \
                 does not support."
            )
        );
        assert!(error.downcast_ref::<DailyLimit>().is_none(), "{error:#}");
    }
    Ok(())
}

/// Google answers a token it does not take with `401` and a JSON-RPC error result in the body,
/// as its Gmail server answered a client not marked as an agent's: the call fails with the status
/// and Google's words, not the body's JSON.
#[test]
fn an_http_refusal_names_the_words_of_its_error_result() -> Result<()> {
    let words = "Request had invalid authentication credentials. Expected OAuth 2 access token.";
    let body = json!({"jsonrpc": "2.0", "id": 1, "result": {
        "resultType": "complete", "isError": true, "content": [{"type": "text", "text": words}]
    }});
    let server = FakeGoogle::start_mcp(vec![McpRoute::new(
        "gmail",
        "search_threads",
        McpReply::http(401, body.to_string()),
    )])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Gmail,
        "0123456789ab",
        dir.path(),
        "gmail",
        &clock,
    );

    let error = mcp
        .call("search_threads", json!({"query": "in:inbox"}))
        .err()
        .ok_or_else(|| anyhow!("a 401 answered the call"))?;

    assert_eq!(
        error.to_string(),
        format!("Google's Gmail MCP server answered search_threads with 401: {words}")
    );
    Ok(())
}

/// An error result fails the call with the tool, the content's text and `google.com/error`, as a
/// [`ToolError`] a caller can take back by type; [`Mcp::call_unless_refused`] answers it as a
/// [`Refusal`] only when the caller says it is about what was asked for.
#[test]
fn an_error_result_names_the_tool_and_is_a_refusal_only_where_the_caller_says() -> Result<()> {
    let google_error =
        json!({"code": 404, "status": "NOT_FOUND", "message": "File not found: 1abc."});
    let server = FakeGoogle::start_mcp(vec![McpRoute::new(
        "drive",
        "read_file_content",
        McpReply::ToolError {
            text: "File not found: 1abc.".to_owned(),
            google_error: Some(google_error.clone()),
        },
    )])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Drive,
        "0123456789ab",
        dir.path(),
        "drive",
        &clock,
    );
    let arguments = json!({"fileId": "1abc"});

    let error = mcp
        .call("read_file_content", arguments.clone())
        .err()
        .context("an error result succeeded")?;
    let refused = mcp.call_unless_refused("read_file_content", arguments.clone(), |error| {
        error.code() == Some(404)
    })?;
    let not_refused = mcp
        .call_unless_refused("read_file_content", arguments, |error| {
            error.reason() == Some("cannotDownloadFile")
        })
        .err()
        .context("an error result the caller does not take succeeded")?;

    let tool_error = error
        .downcast_ref::<ToolError>()
        .with_context(|| format!("not a ToolError: {error:#}"))?;
    assert_eq!(tool_error.tool, "read_file_content");
    assert_eq!(tool_error.status(), Some("NOT_FOUND"));
    assert_eq!(
        error.to_string(),
        format!(
            "Google's read_file_content answered an error: File not found: 1abc. \
             (google.com/error {google_error})"
        )
    );
    assert_eq!(
        refused,
        Err(Refusal {
            status: 404,
            message: "File not found: 1abc.".to_owned()
        })
    );
    assert!(
        not_refused.downcast_ref::<ToolError>().is_some(),
        "{not_refused:#}"
    );
    Ok(())
}

/// Google's answer that the day's allowance is spent, whether an HTTP refusal, a JSON-RPC error
/// or an error result, is not sent again: the call fails with [`DailyLimit`] at once, the mark
/// stands in the usage file for the credential, product and Pacific date, and every later call
/// that Pacific date, of this client or a new one, fails before it sends anything. The next
/// Pacific date, which here begins at 08:00 UTC, sends again.
#[test]
fn the_daily_limit_is_marked_and_refuses_the_rest_of_the_pacific_date() -> Result<()> {
    let words = "Quota exceeded for quota metric 'Queries' and limit 'Queries per day' of service \
                 'gmailmcp.googleapis.com' for consumer 'project_number:000000000000'.";
    for (form, reply) in [
        ("an HTTP refusal", McpReply::daily_limit("gmail")),
        (
            "a JSON-RPC error",
            McpReply::RpcError {
                code: -32603,
                message: words.to_owned(),
                data: Some(daily_limit_error("gmail")),
            },
        ),
        (
            "an error result",
            McpReply::ToolError {
                text: words.to_owned(),
                google_error: Some(daily_limit_error("gmail")),
            },
        ),
    ] {
        let server = FakeGoogle::start_mcp(vec![McpRoute::new("gmail", "search_threads", reply)
            .then(McpReply::Structured(json!({"threads": []})))])?;
        let dir = tempfile::tempdir()?;
        let clock = Clock::at("2026-12-22T07:00:00Z")?;
        let mcp = client(
            &server,
            Product::Gmail,
            "0123456789ab",
            dir.path(),
            "gmail-wren",
            &clock,
        );
        let arguments = json!({"query": "in:inbox", "pageSize": 50});

        let first = mcp
            .call("search_threads", arguments.clone())
            .err()
            .with_context(|| format!("{form}: the daily limit succeeded"))?;
        let sent_first = server.mcp_calls()?.len();
        let marked = usage_file(dir.path())?;
        clock.set("2026-12-22T07:59:59Z")?;
        let again = mcp.call("search_threads", arguments.clone()).err();
        let later = client(
            &server,
            Product::Gmail,
            "0123456789ab",
            dir.path(),
            "gmail-wren",
            &clock,
        )
        .call("search_threads", arguments.clone())
        .err();
        let sent_that_date = server.mcp_calls()?.len();
        clock.set("2026-12-22T08:00:00Z")?;
        let next_date = mcp.call("search_threads", arguments)?;

        let limit = first
            .downcast_ref::<DailyLimit>()
            .with_context(|| format!("{form}: not a DailyLimit: {first:#}"))?;
        assert_eq!(
            limit,
            &DailyLimit {
                product: Product::Gmail,
                date: NaiveDate::from_ymd_opt(2026, 12, 21).context("a date")?,
                source: "gmail-wren".to_owned(),
                message: words.to_owned(),
            },
            "{form}"
        );
        assert_eq!(
            first.to_string(),
            format!(
                "Google's daily limit of Gmail MCP requests for this credential was reached on \
                 2026-12-21 (Pacific); gmail-wren is not read again until the Pacific date \
                 changes: {words}"
            ),
            "{form}"
        );
        assert_eq!(sent_first, 1, "{form}: the daily limit was sent again");
        assert_eq!(
            marked.pointer("/2026-12-21/0123456789ab/products/gmail"),
            Some(&json!({"requests": 10, "daily_limit": words})),
            "{form}"
        );
        for refused in [again, later] {
            let refused = refused.with_context(|| format!("{form}: a later call was sent"))?;
            assert_eq!(
                refused.downcast_ref::<DailyLimit>(),
                Some(limit),
                "{form}: {refused:#}"
            );
        }
        assert_eq!(sent_that_date, 1, "{form}: a call was sent the same date");
        assert_eq!(next_date, json!({"threads": []}), "{form}");
        assert_eq!(server.mcp_calls()?.len(), 2, "{form}");
    }
    Ok(())
}

/// A quota of a minute is no daily limit, though Google answers it as `429`
/// `RESOURCE_EXHAUSTED` too: it is sent again after the wait Google asks for, and each attempt is
/// counted. Each call costs 10 for `search_threads` and 1 for any other tool, per credential and
/// product, with the sources that used the credential. Control: a credential's count holds only
/// its own calls.
#[test]
fn each_attempt_is_counted_per_credential_and_product() -> Result<()> {
    let per_minute = json!({"error": {
        "code": 429,
        "message": "Quota exceeded for quota metric 'Queries' and limit 'Queries per minute per \
                    user' of service 'gmailmcp.googleapis.com'.",
        "status": "RESOURCE_EXHAUSTED",
        "details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": "RATE_LIMIT_EXCEEDED",
            "metadata": {"quota_limit": "QueriesPerMinutePerUser", "quota_unit": "1/min/{project}/{user}"}
        }]
    }});
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "gmail",
            "search_threads",
            McpReply::Structured(json!({"threads": []})),
        ),
        McpRoute::new(
            "gmail",
            "get_message",
            McpReply::http(429, per_minute.to_string()).with_header("Retry-After", "0"),
        )
        .then(McpReply::Structured(json!({"id": "m1"}))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": []})),
        ),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let ada_gmail = client(
        &server,
        Product::Gmail,
        "aaaaaaaaaaaa",
        dir.path(),
        "gmail-ada",
        &clock,
    );
    let ada_drive = client(
        &server,
        Product::Drive,
        "aaaaaaaaaaaa",
        dir.path(),
        "drive",
        &clock,
    );
    let bob_gmail = client(
        &server,
        Product::Gmail,
        "bbbbbbbbbbbb",
        dir.path(),
        "gmail-bob",
        &clock,
    );

    ada_gmail.call("search_threads", json!({"query": "in:inbox"}))?;
    ada_gmail.call("search_threads", json!({"query": "in:inbox"}))?;
    let message = ada_gmail.call("get_message", json!({"messageId": "m1"}))?;
    ada_drive.call("search_files", json!({"query": "trashed = false"}))?;
    bob_gmail.call("search_threads", json!({"query": "in:inbox"}))?;

    assert_eq!(message, json!({"id": "m1"}));
    assert_eq!(server.calls_of("get_message")?.len(), 2);
    assert_eq!(
        usage_file(dir.path())?,
        json!({"2026-12-22": {
            "aaaaaaaaaaaa": {
                "sources": ["drive", "gmail-ada"],
                "products": {"drive": {"requests": 1}, "gmail": {"requests": 22}}
            },
            "bbbbbbbbbbbb": {
                "sources": ["gmail-bob"],
                "products": {"gmail": {"requests": 10}}
            }
        }})
    );
    Ok(())
}

/// Google can answer a failure of the moment as a tool's error result in a `200`: in its words
/// alone, or with the status in `google.com/error`. The call is sent again, and each attempt is
/// counted, whether the answer is JSON or an event stream. Controls: an error result about what
/// was asked, and one whose words only hold the same phrase, are final at once.
#[test]
fn an_error_result_about_the_moment_is_sent_again() -> Result<()> {
    let words = "The service is currently unavailable.";
    let error = |text: &str, google_error: Option<Value>| McpReply::ToolError {
        text: text.to_owned(),
        google_error,
    };
    let unavailable = json!({"code": 503, "message": words, "status": "UNAVAILABLE"});
    let per_minute = json!({
        "code": 429,
        "message": "Quota exceeded for quota metric 'Queries' and limit 'Queries per minute per \
                    user' of service 'gmailmcp.googleapis.com'.",
        "status": "RESOURCE_EXHAUSTED"
    });
    let not_found = json!({"code": 404, "message": "Not found.", "status": "NOT_FOUND"});
    for (form, reply, sent) in [
        ("words alone", error(words, None), 2),
        ("a status", error("Try again.", Some(unavailable)), 2),
        (
            "an event stream",
            McpReply::Events(Box::new(error(words, None))),
            2,
        ),
        ("a quota of a minute", error("", Some(per_minute)), 2),
        ("not found", error("Not found.", Some(not_found)), 1),
        (
            "other words",
            error("Message m1: The service is currently unavailable.", None),
            1,
        ),
    ] {
        let server = FakeGoogle::start_mcp(vec![McpRoute::new("gmail", "get_message", reply)
            .then(McpReply::Structured(json!({"id": "m1"})))])?;
        let dir = tempfile::tempdir()?;
        let clock = Clock::at("2026-12-22T18:00:00Z")?;
        let mcp = client(
            &server,
            Product::Gmail,
            "aaaaaaaaaaaa",
            dir.path(),
            "gmail",
            &clock,
        );

        let answer = mcp.call("get_message", json!({"messageId": "m1"}));

        assert_eq!(answer.is_ok(), sent == 2, "{form}: {answer:?}");
        assert_eq!(server.calls_of("get_message")?.len(), sent, "{form}");
        assert_eq!(
            usage_file(dir.path())?.pointer("/2026-12-22/aaaaaaaaaaaa/products/gmail/requests"),
            Some(&json!(sent)),
            "{form}"
        );
    }
    Ok(())
}

/// An error result about the moment that is there on the last attempt is the tool's error result:
/// the caller gets it with Google's words and code, and may take it for a refusal.
#[test]
fn an_error_result_about_the_moment_stays_the_tools_when_no_attempt_is_left() -> Result<()> {
    let google_error = json!({"code": 503, "message": "Try again.", "status": "UNAVAILABLE"});
    let reply = McpReply::ToolError {
        text: String::new(),
        google_error: Some(google_error),
    };
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new("gmail", "get_message", reply.clone()).then(reply)
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Gmail,
        "aaaaaaaaaaaa",
        dir.path(),
        "gmail",
        &clock,
    );
    mcp.transient_retries.exhaust();

    let error = mcp
        .call("get_message", json!({"messageId": "m1"}))
        .err()
        .context("an error result succeeded")?;
    let refused = mcp.call_unless_refused("get_message", json!({"messageId": "m1"}), |error| {
        error.code() == Some(503)
    })?;

    assert_eq!(
        error.downcast_ref::<ToolError>().map(ToolError::message),
        Some("Try again."),
        "{error:#}"
    );
    assert_eq!(
        refused,
        Err(Refusal {
            status: 503,
            message: "Try again.".to_owned()
        })
    );
    assert_eq!(server.calls_of("get_message")?.len(), 2);
    Ok(())
}

/// A listing follows `nextPageToken` through the `pageToken` argument and collects every page's
/// items; a page token Google repeats ends it with an error rather than a loop.
#[test]
fn pages_follow_the_page_token_and_refuse_a_repeated_one() -> Result<()> {
    let server = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [{"id": "b"}]})),
        )
        .when(|arguments| arguments.get("pageToken") == Some(&json!("page-2"))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [{"id": "z"}], "nextPageToken": "same"})),
        )
        .when(|arguments| arguments.get("query") == Some(&json!("loop"))),
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [{"id": "a"}], "nextPageToken": "page-2"})),
        ),
    ])?;
    let dir = tempfile::tempdir()?;
    let clock = Clock::at("2026-12-22T18:00:00Z")?;
    let mcp = client(
        &server,
        Product::Drive,
        "0123456789ab",
        dir.path(),
        "drive",
        &clock,
    );

    let files = mcp.pages("search_files", json!({"query": "trashed = false"}), "files")?;
    let asked: Vec<Value> = server
        .mcp_calls()?
        .into_iter()
        .map(|call| call.arguments)
        .collect();
    let repeated = mcp
        .pages("search_files", json!({"query": "loop"}), "files")
        .err()
        .context("a repeated page token was followed")?;

    assert_eq!(files, [json!({"id": "a"}), json!({"id": "b"})]);
    assert_eq!(
        asked,
        [
            json!({"query": "trashed = false"}),
            json!({"query": "trashed = false", "pageToken": "page-2"})
        ]
    );
    assert_eq!(
        repeated.to_string(),
        "Google's search_files repeated page token \"same\""
    );
    Ok(())
}

/// The daily limit is read only where Google names a day: in a message, an `ErrorInfo`'s
/// `quota_limit` or `quota_unit`, or a REST reason; a quota of a minute and an error that names a
/// day but no spent quota are none.
#[test]
fn a_daily_limit_is_a_spent_quota_that_names_a_day() {
    let info = |metadata: Value| {
        json!({"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "Quota exceeded.",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "RATE_LIMIT_EXCEEDED", "metadata": metadata}]})
    };
    for (daily, status, error) in [
        (true, 429, daily_limit_error("drive")),
        (
            true,
            429,
            info(json!({"quota_limit": "ReadRequestsPerDayPerProject"})),
        ),
        (true, 429, info(json!({"quota_unit": "1/d/{project}"}))),
        (
            true,
            429,
            json!({"code": 429, "message": "Queries per day exhausted"}),
        ),
        (
            true,
            403,
            json!({"code": 403, "message": "Daily Limit Exceeded",
                "errors": [{"reason": "dailyLimitExceeded", "message": "Daily Limit Exceeded"}]}),
        ),
        (
            false,
            429,
            info(json!({"quota_limit": "QueriesPerMinutePerUser",
            "quota_unit": "1/min/{project}/{user}"})),
        ),
        (
            false,
            429,
            json!({"code": 429, "message": "Too Many Requests"}),
        ),
        (
            false,
            404,
            json!({"code": 404, "message": "File not found: the per day report."}),
        ),
        (
            false,
            403,
            json!({"code": 403, "message": "The user does not have sufficient permissions.",
                "errors": [{"reason": "insufficientFilePermissions"}]}),
        ),
    ] {
        let body = json!({"error": error});
        assert_eq!(
            http_daily_limit(status, &body).is_some(),
            daily,
            "{status} {body}"
        );
    }
}

/// A credential's fingerprint is the first 12 hexadecimal digits of the SHA-256 of its
/// `client_id`, a newline and its `refresh_token`, whatever its secret, or of a bare token
/// trimmed; it holds none of the credential.
#[test]
fn a_fingerprint_names_the_credential_without_holding_it() -> Result<()> {
    let digest = |text: &str| -> String {
        format!("{:x}", Sha256::digest(text.as_bytes()))
            .chars()
            .take(12)
            .collect()
    };
    let user = |secret: &str| {
        Secret::new(format!(
            r#"{{"type":"authorized_user","client_id":"id.apps.example","client_secret":"{secret}","refresh_token":"1//refresh-example"}}"#
        ))
    };

    let printed = fingerprint(&user("secret-one"))?;
    assert_eq!(printed, digest("id.apps.example\n1//refresh-example"));
    assert_eq!(fingerprint(&user("secret-two"))?, printed);
    assert_eq!(printed.len(), 12);
    assert!(
        printed.chars().all(|digit| digit.is_ascii_hexdigit()),
        "{printed}"
    );
    assert_eq!(
        fingerprint(&Secret::new(" ya29.example\n".to_owned()))?,
        digest("ya29.example")
    );
    Ok(())
}

/// Each product's server is its own host, and under `CTX_GOOGLE_API_BASE` its own path; the
/// Pacific date turns over at midnight in Los Angeles, not in UTC.
#[test]
fn each_product_has_its_endpoint_and_the_date_is_pacific() -> Result<()> {
    for (product, path) in [
        (Product::Gmail, "gmailmcp"),
        (Product::Drive, "drivemcp"),
        (Product::Calendar, "calendarmcp"),
    ] {
        assert_eq!(product.host_prefix(), path);
        assert_eq!(
            product.url_under("http://127.0.0.1:9/"),
            format!("http://127.0.0.1:9/{path}/mcp/v1")
        );
    }
    for (now, date) in [
        ("2026-12-22T07:59:59Z", "2026-12-21"),
        ("2026-12-22T08:00:00Z", "2026-12-22"),
        ("2026-07-01T06:59:59Z", "2026-06-30"),
        ("2026-07-01T07:00:00Z", "2026-07-01"),
    ] {
        let now = DateTime::parse_from_rfc3339(now)?.with_timezone(&Utc);
        assert_eq!(pacific_date(now).to_string(), date, "{now}");
    }
    Ok(())
}
