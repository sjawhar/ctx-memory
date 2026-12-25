//! The Gmail source against the fake Google's Gmail MCP server: its search, its cursor, message
//! dates, list exclusions, thread resolution, and `ctx fetch` end to end.

use std::path::Path;

use anyhow::{Context as _, Result};
use ctx_memory::source::{self, Request, SourceOutcome};
use serde_json::{json, Value};

use crate::fixtures::{
    fetch_from, remove_scratch, run_conformance, scratch, source_spec, timestamp,
};
use crate::support::fake_google::{clear_google_environment, FakeGoogle, McpReply, McpRoute};

/// A message as Gmail's MCP tools give it with `PLAIN_TEXT`, received at `time` (RFC 3339).
pub(super) fn gmail_message(id: &str, time: &str, subject: &str, body: &str) -> Result<Value> {
    Ok(json!({
        "id": id,
        "threadId": "cccccccccccccccc",
        "internalDate": timestamp(time)?.timestamp_millis().to_string(),
        "date": time,
        "subject": subject,
        "sender": "ada@example.org",
        "toRecipients": ["grace@example.org"],
        "addressDisplayNames": [{"emailAddress": "ada@example.org", "displayName": "Ada"}],
        "labelIds": ["INBOX"],
        "plaintextBody": body
    }))
}

/// GitHub's notification mail about a repository, as Gmail's MCP tools give it: no
/// `X-GitHub-*` header, since they give none.
fn github_mail(id: &str, subject: &str) -> Result<Value> {
    let mut message = gmail_message(id, "2026-10-25T16:00:00Z", subject, "@example-person")?;
    if let Some(fields) = message.as_object_mut() {
        fields.insert("sender".to_owned(), json!("notifications@github.com"));
        fields.insert("addressDisplayNames".to_owned(), json!([]));
    }
    Ok(message)
}

/// What `search_threads` lists of `messages`: each a thread of its own, with the message's
/// metadata.
fn search_page(messages: &[&Value]) -> Value {
    let threads = messages
        .iter()
        .map(|message| {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            json!({
                "id": format!("thread-{}", id.as_str().unwrap_or_default()),
                "messageCount": 1,
                "messages": [{
                    "id": id,
                    "date": message.get("date"),
                    "labelIds": message.get("labelIds"),
                    "sender": message.get("sender")
                }]
            })
        })
        .collect::<Vec<_>>();
    json!({ "threads": threads })
}

/// The MCP routes of a mailbox whose search lists `messages` and whose `get_message` answers
/// each of them.
pub(super) fn mailbox(messages: &[&Value]) -> Vec<McpRoute> {
    let mut routes = vec![McpRoute::new(
        "gmail",
        "search_threads",
        McpReply::Structured(search_page(messages)),
    )];
    for message in messages {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        routes.push(
            McpRoute::new(
                "gmail",
                "get_message",
                McpReply::Structured((*message).clone()),
            )
            .when(move |arguments| arguments.get("messageId") == Some(&id)),
        );
    }
    routes
}

/// A fetch of the built-in Gmail source from `cursor`, with the window ending at `window_end`
/// and the source's state under `root`'s data directory, where its usage file goes.
fn fetch(root: &Path, cursor: Option<&str>, window_end: &str) -> Result<Request> {
    let cursors = cursor.map(|cursor| ("me", cursor));
    fetch_from(root, "gmail", json!({}), cursors.as_slice(), window_end, 24)
}

/// Runs the built-in Gmail source on `request` against `server`.
fn run(server: &FakeGoogle, request: &Request) -> Result<SourceOutcome> {
    server.use_in_environment("ya29.gmail-test");
    let source = source::open(&source_spec("gmail", "")?, "gmail")?;
    let outcome = run_conformance(source.as_ref(), request);
    clear_google_environment();
    Ok(outcome)
}

fn record_pointers(outcome: &SourceOutcome) -> Vec<String> {
    outcome
        .records
        .iter()
        .map(|record| record.pointer.clone())
        .collect()
}

fn cursor(outcome: &SourceOutcome) -> Option<String> {
    outcome
        .streams
        .get("me")
        .and_then(|stream| stream.cursor.clone())
}

/// The cursor v0.4.22 wrote, a history ID with the time beside it, moves to the seen form on
/// the first fetch through Gmail's MCP server: one `search_threads` call, of metadata alone, 50
/// threads a page, from an hour before that time, then one `get_message` of `PLAIN_TEXT` for
/// each new message. Every request goes to the Gmail MCP server's path.
#[test]
fn a_history_id_cursor_moves_to_the_seen_form_on_the_first_mcp_fetch() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("gmail-mcp-migrate")?;
    let overlap = gmail_message(
        "00000000000000a1",
        "2026-10-25T11:30:00Z",
        "Overlap",
        "first",
    )?;
    let late = gmail_message("00000000000000a2", "2026-10-25T17:30:00Z", "Late", "second")?;
    let server = FakeGoogle::start_mcp(mailbox(&[&overlap, &late]))?;
    let outcome = run(
        &server,
        &fetch(
            &root,
            Some("13451822@2026-10-25T12:00:00Z"),
            "2026-10-25T18:00:00Z",
        )?,
    )?;
    let calls = server.mcp_calls()?;
    let requests = server.requests()?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    assert_eq!(
        record_pointers(&outcome),
        ["gmail:00000000000000a1", "gmail:00000000000000a2"]
    );
    assert_eq!(
        cursor(&outcome).as_deref(),
        Some("2026-10-25T18:00:00Z;00000000000000a2")
    );
    let tools = calls
        .iter()
        .map(|call| (call.tool.as_str(), call.arguments.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        tools,
        [
            (
                "search_threads",
                json!({
                    "query": format!(
                        "-category:promotions -category:social after:{}",
                        timestamp("2026-10-25T11:00:00Z")?.timestamp()
                    ),
                    "view": "THREAD_VIEW_METADATA_ONLY",
                    "pageSize": 50
                })
            ),
            (
                "get_message",
                json!({"messageId": "00000000000000a1", "messageFormat": "PLAIN_TEXT"})
            ),
            (
                "get_message",
                json!({"messageId": "00000000000000a2", "messageFormat": "PLAIN_TEXT"})
            ),
        ]
    );
    assert!(
        requests
            .iter()
            .all(|request| request == "POST /gmailmcp/mcp/v1"),
        "{requests:?}"
    );
    Ok(())
}

/// A message the search names and Google answers it does not hold (an error result of code
/// `404`, `NOT_FOUND`) is skipped with a warning, and the stream reads on to the window end.
#[test]
fn a_gmail_message_google_no_longer_holds_is_skipped() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("gmail-gone")?;
    let gone = gmail_message("00000000000000b1", "2026-10-25T17:10:00Z", "Gone", "gone")?;
    let kept = gmail_message("00000000000000b2", "2026-10-25T17:20:00Z", "Kept", "kept")?;
    let mut routes = vec![McpRoute::new(
        "gmail",
        "get_message",
        McpReply::ToolError {
            text: "Requested entity was not found.".to_owned(),
            google_error: Some(json!({
                "code": 404,
                "message": "Requested entity was not found.",
                "status": "NOT_FOUND"
            })),
        },
    )
    .when(|arguments| arguments.get("messageId") == Some(&json!("00000000000000b1")))];
    routes.extend(mailbox(&[&gone, &kept]));
    let server = FakeGoogle::start_mcp(routes)?;
    let outcome = run(
        &server,
        &fetch(&root, Some("2026-10-25T17:00:00Z;"), "2026-10-25T18:00:00Z")?,
    )?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    assert_eq!(record_pointers(&outcome), ["gmail:00000000000000b2"]);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("1 message(s)")),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        cursor(&outcome).as_deref(),
        Some("2026-10-25T18:00:00Z;00000000000000b1,00000000000000b2")
    );
    Ok(())
}

/// Only Google's own answer that a message does not exist skips it. An HTTP `404` from
/// something in front of the server, or an error result about the call, ends the stream with an
/// error that names the message, and its cursor stays where it was.
#[test]
fn a_gmail_error_that_is_not_not_found_ends_the_stream_and_holds_its_cursor() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let message = gmail_message("00000000000000c1", "2026-10-25T17:10:00Z", "Held", "held")?;
    for (case, reply) in [
        ("an HTTP 404", McpReply::http(404, "")),
        (
            "a refusal of the call",
            McpReply::ToolError {
                text: "Insufficient Permission".to_owned(),
                google_error: Some(json!({
                    "code": 403,
                    "message": "Insufficient Permission",
                    "status": "PERMISSION_DENIED"
                })),
            },
        ),
    ] {
        let root = scratch("gmail-foreign-404")?;
        let server = FakeGoogle::start_mcp(vec![
            McpRoute::new(
                "gmail",
                "search_threads",
                McpReply::Structured(search_page(&[&message])),
            ),
            McpRoute::new("gmail", "get_message", reply),
        ])?;
        let outcome = run(
            &server,
            &fetch(&root, Some("2026-10-25T17:00:00Z;"), "2026-10-25T18:00:00Z")?,
        )?;
        remove_scratch(&root)?;

        let stream = outcome
            .streams
            .get("me")
            .with_context(|| format!("{case}: the me stream ended"))?;
        assert_eq!(stream.cursor, None, "{case}");
        assert!(
            stream
                .error
                .as_deref()
                .is_some_and(|error| error.contains("00000000000000c1")),
            "{case}: {stream:?}"
        );
    }
    Ok(())
}

/// A message dated later than any clock has reached is stored at the window end, and the cursor
/// moves past it.
#[test]
fn a_gmail_message_dated_in_the_future_is_stored_and_the_cursor_moves() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let root = scratch("gmail-future-dated")?;
    let skewed = gmail_message(
        "eeeeeeeeeeeeeeee",
        "2100-01-01T00:00:00Z",
        "Skewed",
        "skewed",
    )?;
    let first = gmail_message("aaaaaaaaaaaaaaaa", "2026-10-25T16:00:00Z", "First", "first")?;
    let server = FakeGoogle::start_mcp(mailbox(&[&skewed, &first]))?;
    let outcome = run(
        &server,
        &fetch(&root, Some("2026-10-25T00:00:00Z;"), "2026-10-25T18:00:00Z")?,
    )?;
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    assert_eq!(
        outcome
            .records
            .iter()
            .map(|record| (record.pointer.clone(), record.ts, record.context))
            .collect::<Vec<_>>(),
        vec![
            (
                "gmail:eeeeeeeeeeeeeeee".to_owned(),
                timestamp("2026-10-25T18:00:00Z")?,
                false
            ),
            (
                "gmail:aaaaaaaaaaaaaaaa".to_owned(),
                timestamp("2026-10-25T16:00:00Z")?,
                false
            ),
        ]
    );
    assert_eq!(
        cursor(&outcome).as_deref(),
        Some("2026-10-25T18:00:00Z;eeeeeeeeeeeeeeee")
    );
    Ok(())
}

/// With `CTX_GMAIL_EXCLUDE_LIST_IDS` naming List-IDs, the built-in source's search leaves each
/// list's mail out with a `-list:` term, since no MCP tool gives a message's `List-Id`. Control:
/// without the variable the search has no such term.
#[test]
fn mail_from_a_list_the_environment_excludes_is_left_out_of_the_search() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    ctx_memory::source::enable_content_net();
    for excluded in [true, false] {
        let root = scratch(&format!("gmail-list-{excluded}"))?;
        let server = FakeGoogle::start_mcp(mailbox(&[]))?;
        if excluded {
            std::env::set_var(
                "CTX_GMAIL_EXCLUDE_LIST_IDS",
                "other.example-org.github.com,Private.Example-Org.github.com",
            );
        }
        let outcome = run(
            &server,
            &fetch(&root, Some("2026-10-25T17:00:00Z;"), "2026-10-25T18:00:00Z")?,
        )?;
        std::env::remove_var("CTX_GMAIL_EXCLUDE_LIST_IDS");
        let calls = server.mcp_calls()?;
        remove_scratch(&root)?;

        assert!(!outcome.has_errors(), "{:#?}", outcome.error);
        let after = timestamp("2026-10-25T16:00:00Z")?.timestamp();
        let query = if excluded {
            format!("-category:promotions -category:social after:{after} -list:other.example-org.github.com -list:private.example-org.github.com")
        } else {
            format!("-category:promotions -category:social after:{after}")
        };
        let queries = calls
            .iter()
            .map(|call| call.arguments.get("query").cloned())
            .collect::<Vec<_>>();
        assert_eq!(queries, [Some(json!(query))], "excluded: {excluded}");
    }
    Ok(())
}

/// Runs the `ctx` binary against a tree whose one source is the built-in Gmail source, with
/// `arguments` after the tree, the fake Google at `base` and `environment` set.
fn run_ctx(
    root: &Path,
    base: &str,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<std::process::Output> {
    let tree = root.join("tree");
    if !tree.exists() {
        std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
        std::fs::write(
            tree.join("ctx.toml"),
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"gmail\"\nkind = \"gmail\"\n",
        )?;
    }
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .args([
            "--json",
            "--memory",
            tree.to_str().context("tree path is not valid UTF-8")?,
        ])
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_GOOGLE_API_BASE", base)
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.gmail-test")
        .env_remove("SLACK_TOKEN");
    for variable in ctx_memory::source::EXCLUSION_VARIABLES {
        command.env_remove(variable);
    }
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().context("running ctx")
}

/// The MCP route of a thread whose `get_thread` answers `messages`.
fn thread_route(messages: &[Value]) -> McpRoute {
    McpRoute::new(
        "gmail",
        "get_thread",
        McpReply::Structured(json!({
            "id": "cccccccccccccccc",
            "messageCount": messages.len(),
            "messages": messages
        })),
    )
    .when(|arguments| {
        arguments == &json!({"threadId": "cccccccccccccccc", "messageFormat": "PLAIN_TEXT"})
    })
}

/// `ctx resolve` of a thread reads it with one `get_thread` of `PLAIN_TEXT`, without a Slack
/// token, and answers its messages in time order.
#[test]
fn gmail_thread_resolution_works_without_a_slack_token_and_orders_messages() -> Result<()> {
    let root = scratch("gmail-resolve")?;
    let server = FakeGoogle::start_mcp(vec![thread_route(&[
        gmail_message(
            "bbbbbbbbbbbbbbbb",
            "2026-10-25T17:00:00Z",
            "Second message",
            "second Gmail message",
        )?,
        gmail_message(
            "aaaaaaaaaaaaaaaa",
            "2026-10-25T16:00:00Z",
            "First message",
            "first Gmail message",
        )?,
    ])])?;
    let output = run_ctx(
        &root,
        server.base(),
        &["resolve", "gmail:thread/cccccccccccccccc"],
        &[],
    )?;
    let calls = server.mcp_calls()?;
    remove_scratch(&root)?;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        calls
            .iter()
            .map(|call| call.tool.as_str())
            .collect::<Vec<_>>(),
        ["get_thread"]
    );
    let response: Value = serde_json::from_slice(&output.stdout)?;
    let text = response
        .pointer("/data/results/0/text")
        .and_then(Value::as_str)
        .context("Gmail thread resolution returned text")?;
    let first = text
        .find("first Gmail message")
        .context("first message present")?;
    let second = text
        .find("second Gmail message")
        .context("second message present")?;
    assert!(first < second);
    assert!(text.contains("Message-Id: aaaaaaaaaaaaaaaa"), "{text}");
    Ok(())
}

/// `ctx resolve` given `CTX_GMAIL_EXCLUDE_LIST_IDS` refuses without `--content-net`, naming
/// the argument. With it, the resolve searches for the list's mail over the span of the
/// thread's messages, from a second before the earliest to a second after the latest, and when
/// that search names the thread, answers none of its messages and logs each as withheld for its
/// list. Control: when the search names no thread, the resolve answers the whole thread and
/// logs nothing as withheld.
#[test]
fn a_resolve_given_an_excluded_list_needs_content_net_and_withholds_its_threads() -> Result<()> {
    let list_query = format!(
        "list:private.example-org.github.com after:{} before:{}",
        timestamp("2026-10-25T15:59:59Z")?.timestamp(),
        timestamp("2026-10-25T17:00:01Z")?.timestamp()
    );
    for (content_net, found) in [(false, true), (true, true), (true, false)] {
        let root = scratch(&format!("gmail-resolve-list-{content_net}-{found}"))?;
        let listed = gmail_message(
            "dddddddddddddddd",
            "2026-10-25T16:00:00Z",
            "[example-org/private] CI failed",
            "listed",
        )?;
        let threads = if found {
            json!([{
                "id": "cccccccccccccccc",
                "messageCount": 2,
                "messages": [{"id": "dddddddddddddddd", "date": "2026-10-25T16:00:00Z"}]
            }])
        } else {
            json!([])
        };
        let query = json!(list_query);
        let server = FakeGoogle::start_mcp(vec![
            thread_route(&[
                listed,
                gmail_message(
                    "aaaaaaaaaaaaaaaa",
                    "2026-10-25T17:00:00Z",
                    "Lunch",
                    "unlisted",
                )?,
            ]),
            McpRoute::new(
                "gmail",
                "search_threads",
                McpReply::Structured(json!({ "threads": threads })),
            )
            .when(move |arguments| arguments.get("query") == Some(&query)),
        ])?;
        let mut arguments = vec!["resolve", "gmail:thread/cccccccccccccccc"];
        if content_net {
            arguments.insert(0, "--content-net");
        }
        let output = run_ctx(
            &root,
            server.base(),
            &arguments,
            &[(
                "CTX_GMAIL_EXCLUDE_LIST_IDS",
                "private.example-org.github.com",
            )],
        )?;
        let calls = server.mcp_calls()?;
        remove_scratch(&root)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);

        if !content_net {
            let said = format!("{stderr}{stdout}");
            assert!(!output.status.success(), "{said}");
            assert!(said.contains("--content-net"), "{said}");
            continue;
        }
        assert_eq!(
            calls
                .iter()
                .map(|call| call.tool.as_str())
                .collect::<Vec<_>>(),
            ["get_thread", "search_threads"],
            "found: {found}"
        );
        let response: Value = serde_json::from_slice(&output.stdout)?;
        let text = response
            .pointer("/data/results/0/text")
            .and_then(Value::as_str);
        if found {
            assert!(text.is_none(), "{response}");
            for pointer in ["gmail:dddddddddddddddd", "gmail:aaaaaaaaaaaaaaaa"] {
                let line = format!(
                    r#"{{"event":"withheld","reason":"private-list-id","pointer":"{pointer}"}}"#
                );
                assert!(stderr.contains(&line), "{line}: {stderr}");
            }
            continue;
        }
        assert!(output.status.success(), "{stderr}");
        let text = text.context("Gmail thread resolution returned text")?;
        assert!(text.contains("Message-Id: aaaaaaaaaaaaaaaa"), "{text}");
        assert!(text.contains("Message-Id: dddddddddddddddd"), "{text}");
        assert!(!stderr.contains("\"withheld\""), "{stderr}");
    }
    Ok(())
}

/// `ctx fetch` given an exclusion variable that names anything, and no `--content-net`, stops
/// before it reads anything, naming the variable and the argument, so a deployment that sets
/// one never runs a ctx that would store what it excludes. Control: a value that names nothing,
/// `,`, as a secret with no address yet holds, is no setting, and the fetch does not stop for it.
#[test]
fn a_fetch_given_an_exclusion_without_content_net_stops_before_it_reads() -> Result<()> {
    for variable in ctx_memory::source::EXCLUSION_VARIABLES {
        for (value, refused) in [("SYNTH", true), (",", false)] {
            let root = scratch(&format!("fetch-gate-{variable}-{refused}"))?;
            let server = FakeGoogle::start_mcp(mailbox(&[]))?;
            let output = run_ctx(&root, server.base(), &["fetch"], &[(variable, value)])?;
            let requests = server.requests()?;
            remove_scratch(&root)?;
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            );
            if refused {
                assert!(!output.status.success(), "{variable}: {said}");
                assert!(
                    said.contains("--content-net") && said.contains(variable),
                    "{said}"
                );
                assert!(requests.is_empty(), "{variable}: {requests:?}");
            } else {
                assert!(!said.contains("--content-net"), "{variable}: {said}");
            }
        }
    }
    Ok(())
}

/// The pointers of the records every window under `windows` holds, sorted.
fn window_pointers(windows: &Path) -> Result<Vec<String>> {
    let mut pointers = Vec::new();
    for entry in std::fs::read_dir(windows)
        .with_context(|| format!("reading {}", windows.display()))?
        .filter_map(Result::ok)
    {
        let Ok(text) = std::fs::read_to_string(entry.path().join("records.jsonl")) else {
            continue;
        };
        for line in text.lines() {
            let value: Value = serde_json::from_str(line)?;
            pointers.extend(
                value
                    .pointer("/record/pointer")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    pointers.sort();
    Ok(pointers)
}

/// `ctx fetch` reads Gmail through its MCP server alone: no request reaches a path of Gmail's
/// REST API, the usage file in the data directory counts each call (10 for the one search page,
/// 1 for each `get_message`) for the source's credential, and the stream's cursor is the seen
/// form.
#[test]
fn ctx_fetch_reads_gmail_through_mcp_alone_and_counts_its_calls() -> Result<()> {
    let root = scratch("gmail-fetch-mcp")?;
    let first = gmail_message("aaaaaaaaaaaaaaaa", "2026-10-25T16:00:00Z", "First", "first")?;
    let second = gmail_message(
        "bbbbbbbbbbbbbbbb",
        "2026-10-25T17:30:00Z",
        "Second",
        "second",
    )?;
    let server = FakeGoogle::start_mcp(mailbox(&[&first, &second]))?;
    let output = run_ctx(
        &root,
        server.base(),
        &["fetch", "--window-end", "2026-10-25T18:00:00Z"],
        &[],
    )?;
    let stored = window_pointers(&root.join("data/windows"));
    let usage = std::fs::read(root.join("data/google-mcp-usage.json"));
    let cursors = std::fs::read(root.join("data/cursors.json"));
    let requests = server.requests()?;
    remove_scratch(&root)?;

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stored?,
        ["gmail:aaaaaaaaaaaaaaaa", "gmail:bbbbbbbbbbbbbbbb"]
    );
    assert_eq!(
        requests, ["POST /gmailmcp/mcp/v1"; 3],
        "every request is a call of the Gmail MCP server"
    );
    let usage: Value = serde_json::from_slice(&usage?)?;
    let days = usage.as_object().context("the usage file is per date")?;
    assert_eq!(days.len(), 1, "one Pacific date: {usage}");
    let spent = days
        .values()
        .filter_map(Value::as_object)
        .flat_map(|credentials| credentials.values())
        .collect::<Vec<_>>();
    assert_eq!(
        spent,
        [&json!({"sources": ["gmail"], "products": {"gmail": {"requests": 12}}})],
        "one credential: {usage}"
    );
    let cursors: Value = serde_json::from_slice(&cursors?)?;
    assert_eq!(
        cursors.pointer("/sources/gmail/me/cursor"),
        Some(&json!("2026-10-25T18:00:00Z;bbbbbbbbbbbbbbbb")),
        "{cursors}"
    );
    Ok(())
}

/// With `github_notification_rule = "eligible-only"`, GitHub's notification mail read through
/// Gmail's MCP tools is kept: they give no `X-GitHub-Reason`, which the rule judges a mail by.
/// Control: without the key the same fetch stores the same mail.
#[test]
fn github_notification_mail_read_through_mcp_is_kept_under_eligible_only() -> Result<()> {
    for ruled in [true, false] {
        let root = scratch(&format!("gmail-eligible-{ruled}"))?;
        let mention = github_mail("aaaaaaaaaaaaaaaa", "Re: [example-org/repo] Fix (#1)")?;
        let followed = github_mail("bbbbbbbbbbbbbbbb", "Re: [example-org/repo] Docs (#2)")?;
        let server = FakeGoogle::start_mcp(mailbox(&[&mention, &followed]))?;
        let tree = root.join("tree");
        std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
        let rule = if ruled {
            "github_notification_rule = \"eligible-only\"\n"
        } else {
            ""
        };
        std::fs::write(
            tree.join("ctx.toml"),
            format!(
                "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"gmail\"\nkind = \"gmail\"\n{rule}\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n"
            ),
        )?;
        let output = run_ctx(
            &root,
            server.base(),
            &[
                "fetch",
                "--source",
                "gmail",
                "--window-end",
                "2026-10-25T18:00:00Z",
            ],
            &[],
        )?;
        let stored = window_pointers(&root.join("data/windows"));
        remove_scratch(&root)?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            stored?,
            ["gmail:aaaaaaaaaaaaaaaa", "gmail:bbbbbbbbbbbbbbbb"],
            "ruled: {ruled}"
        );
    }
    Ok(())
}
