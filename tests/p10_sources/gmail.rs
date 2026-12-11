//! The Gmail source: its history, its listings, message dates and thread resolution.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use ctx_memory::source::{self, FetchRequest, Request, SourceRef};
use serde_json::{json, Value};

use crate::fixtures::{
    fetch_from, fetch_request, remove_scratch, run_conformance, scratch, source_spec, timestamp,
};
use crate::support;
use crate::support::fake_google::{clear_google_environment, environment_lock, FakeGoogle};

#[test]
fn a_gmail_history_entry_whose_message_is_gone_is_skipped() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _environment = environment_lock();
    let root = scratch("gmail-gone")?;
    let server = FakeGoogle::start(vec![
        (
            "/gmail/v1/users/me/history",
            json!({
                "history": [{"id": "900", "messagesAdded": [
                    {"message": {"id": "aaaaaaaaaaaaaaaa"}},
                    {"message": {"id": "bbbbbbbbbbbbbbbb"}}
                ]}],
                "historyId": "1000"
            }),
        ),
        (
            // The second message was deleted after the history named it, so Gmail answers
            // its route with 404; this server answers an unregistered route the same way.
            "/gmail/v1/users/me/messages/aaaaaaaaaaaaaaaa",
            json!({
                "id": "aaaaaaaaaaaaaaaa",
                "threadId": "cccccccccccccccc",
                "internalDate": "1792944000000",
                "payload": {
                    "headers": [{"name": "Subject", "value": "An example"}],
                    "mimeType": "text/plain",
                    "body": {"data": "Zmlyc3Q="}
                }
            }),
        ),
    ])?;
    server.use_in_environment("ya29.gmail-test");

    let spec = source_spec("gmail", "")?;
    let request = Request::Fetch(FetchRequest {
        protocol: source::PROTOCOL_VERSION,
        source: SourceRef {
            id: "gmail".to_owned(),
            kind: "gmail".to_owned(),
            scheme: "gmail".to_owned(),
        },
        config: json!({}),
        window_end: timestamp("2026-10-25T18:00:00Z")?,
        backfill_hours: 24,
        cursors: BTreeMap::from([("me".to_owned(), "850@2026-10-24T00:00:00Z".to_owned())]),
        discovered: Vec::new(),
        state_dir: root.join("state"),
        exclude: Vec::new(),
    });
    let source = source::open(&spec, "gmail")?;
    let outcome = run_conformance(source.as_ref(), &request);

    clear_google_environment();
    remove_scratch(&root)?;

    // One message gone does not stop the stream, and its history is still walked to the end.
    assert!(!outcome.has_errors(), "{:#?}", outcome.error);
    let pointers: Vec<String> = outcome
        .records
        .iter()
        .map(|record| record.pointer.clone())
        .collect();
    assert_eq!(pointers, vec!["gmail:aaaaaaaaaaaaaaaa".to_owned()]);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("1 message(s)")),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        outcome
            .streams
            .get("me")
            .and_then(|stream| stream.cursor.clone()),
        Some("1000@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// A Gmail message in `full` format, dated `internal_date` in epoch milliseconds.
fn gmail_message(id: &str, internal_date: &str) -> Value {
    json!({
        "id": id,
        "threadId": "cccccccccccccccc",
        "internalDate": internal_date,
        "payload": {
            "headers": [{"name": "Subject", "value": id}],
            "mimeType": "text/plain",
            "body": {"data": "Zmlyc3Q="}
        }
    })
}

/// `gmail_message` with the `List-Id` GitHub gives a repository's notification mail.
fn notification(id: &str, internal_date: &str) -> Value {
    let mut message = gmail_message(id, internal_date);
    if let Some(headers) = message
        .pointer_mut("/payload/headers")
        .and_then(Value::as_array_mut)
    {
        headers.push(json!({
            "name": "List-ID",
            "value": "example-org/private <private.example-org.github.com>"
        }));
    }
    message
}

/// With `CTX_GMAIL_EXCLUDE_LIST_IDS` naming a repository's List-ID, the built-in source stores
/// none of that repository's notification mail from the history, and the cursor moves past it.
/// Control: the same history without the variable stores it.
#[test]
fn mail_from_a_list_the_environment_excludes_is_not_fetched() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _environment = environment_lock();
    for excluded in [true, false] {
        let root = scratch(&format!("gmail-list-{excluded}"))?;
        let server = FakeGoogle::start(vec![
            (
                "/gmail/v1/users/me/history",
                json!({
                    "history": [{"id": "900", "messagesAdded": [
                        {"message": {"id": "dddddddddddddddd"}},
                        {"message": {"id": "aaaaaaaaaaaaaaaa"}}
                    ]}],
                    "historyId": "1000"
                }),
            ),
            (
                "/gmail/v1/users/me/messages/dddddddddddddddd",
                notification("dddddddddddddddd", "1792944000000"),
            ),
            (
                "/gmail/v1/users/me/messages/aaaaaaaaaaaaaaaa",
                gmail_message("aaaaaaaaaaaaaaaa", "1792944000000"),
            ),
        ])?;
        server.use_in_environment("ya29.gmail-test");
        ctx_memory::source::enable_content_net();
        if excluded {
            std::env::set_var(
                "CTX_GMAIL_EXCLUDE_LIST_IDS",
                "other.example-org.github.com,private.example-org.github.com",
            );
        }

        let spec = source_spec("gmail", "")?;
        let request = Request::Fetch(FetchRequest {
            protocol: source::PROTOCOL_VERSION,
            source: SourceRef {
                id: "gmail".to_owned(),
                kind: "gmail".to_owned(),
                scheme: "gmail".to_owned(),
            },
            config: json!({}),
            window_end: timestamp("2026-10-25T18:00:00Z")?,
            backfill_hours: 24,
            cursors: BTreeMap::from([("me".to_owned(), "850@2026-10-24T00:00:00Z".to_owned())]),
            discovered: Vec::new(),
            state_dir: root.join("state"),
            exclude: Vec::new(),
        });
        let source = source::open(&spec, "gmail")?;
        let outcome = run_conformance(source.as_ref(), &request);

        std::env::remove_var("CTX_GMAIL_EXCLUDE_LIST_IDS");
        clear_google_environment();
        remove_scratch(&root)?;

        assert!(!outcome.has_errors(), "{:#?}", outcome.error);
        let pointers: Vec<String> = outcome
            .records
            .iter()
            .map(|record| record.pointer.clone())
            .collect();
        let stored = if excluded {
            vec!["gmail:aaaaaaaaaaaaaaaa".to_owned()]
        } else {
            vec![
                "gmail:dddddddddddddddd".to_owned(),
                "gmail:aaaaaaaaaaaaaaaa".to_owned(),
            ]
        };
        assert_eq!(pointers, stored, "excluded: {excluded}");
        assert_eq!(
            outcome
                .streams
                .get("me")
                .and_then(|stream| stream.cursor.clone()),
            Some("1000@2026-10-25T18:00:00Z".to_owned())
        );
    }
    Ok(())
}

/// Runs the `ctx` binary against a tree whose one source is the built-in Gmail source, with
/// `arguments` after the tree, the fake Google at `base` and `environment` set.
fn run_ctx(
    root: &std::path::Path,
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
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.gmail-test");
    for variable in ctx_memory::source::EXCLUSION_VARIABLES {
        command.env_remove(variable);
    }
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().context("running ctx")
}

/// `ctx --content-net resolve` of a thread, as the server runs it for a caller, answers none of
/// the mail `CTX_GMAIL_EXCLUDE_LIST_IDS` names in the environment of the process that resolves,
/// and the rest of the thread as before, and logs the drop to standard error by its pointer
/// alone. Controls: without the variable it answers the whole thread and logs nothing; with the
/// variable and without `--content-net` it refuses, naming the argument.
#[test]
fn a_resolve_answers_no_mail_from_a_list_the_environment_excludes() -> Result<()> {
    let _environment = environment_lock();
    for (excluded, content_net) in [(true, true), (false, false), (true, false)] {
        let root = scratch(&format!("gmail-resolve-list-{excluded}-{content_net}"))?;
        let server = FakeGoogle::start(vec![(
            "/gmail/v1/users/me/threads/cccccccccccccccc",
            json!({"messages": [
                notification("dddddddddddddddd", "1792944000000"),
                gmail_message("aaaaaaaaaaaaaaaa", "1792947600000"),
            ]}),
        )])?;
        let mut arguments = vec!["resolve", "gmail:thread/cccccccccccccccc"];
        if content_net {
            arguments.insert(0, "--content-net");
        }
        let environment: &[(&str, &str)] = if excluded {
            &[(
                "CTX_GMAIL_EXCLUDE_LIST_IDS",
                "Private.Example-Org.github.com",
            )]
        } else {
            &[]
        };
        let output = run_ctx(&root, server.base(), &arguments, environment)?;
        remove_scratch(&root)?;
        let stderr = String::from_utf8_lossy(&output.stderr);

        if excluded && !content_net {
            let said = format!("{stderr}{}", String::from_utf8_lossy(&output.stdout));
            assert!(!output.status.success(), "{said}");
            assert!(said.contains("--content-net"), "{said}");
            continue;
        }
        assert!(output.status.success(), "{stderr}");
        let response: Value = serde_json::from_slice(&output.stdout)?;
        let text = response
            .pointer("/data/results/0/text")
            .and_then(Value::as_str)
            .context("Gmail thread resolution returned text")?;
        assert!(text.contains("Message-Id: aaaaaaaaaaaaaaaa"), "{text}");
        assert_eq!(
            text.contains("Message-Id: dddddddddddddddd"),
            !excluded,
            "excluded: {excluded}: {text}"
        );
        let logged = stderr
            .lines()
            .filter(|line| line.contains("\"withheld\""))
            .collect::<Vec<_>>();
        if excluded {
            assert_eq!(
                logged,
                [
                    r#"{"event":"withheld","reason":"private-list-id","pointer":"gmail:dddddddddddddddd"}"#
                ]
            );
            assert!(!stderr.contains("example-org/private"), "{stderr}");
        } else {
            assert!(logged.is_empty(), "{stderr}");
        }
    }
    Ok(())
}

/// `ctx fetch` given an exclusion variable that names anything, and no `--content-net`, stops
/// before it reads anything, naming the variable and the argument, so a deployment that sets
/// one never runs a ctx that would store what it excludes. Control: a value that names nothing,
/// `,`, as a secret with no address yet holds, is no setting, and the fetch does not stop for it.
#[test]
fn a_fetch_given_an_exclusion_without_content_net_stops_before_it_reads() -> Result<()> {
    let _environment = environment_lock();
    for variable in ctx_memory::source::EXCLUSION_VARIABLES {
        for (value, refused) in [("SYNTH", true), (",", false)] {
            let root = scratch(&format!("fetch-gate-{variable}-{refused}"))?;
            let server = FakeGoogle::start(Vec::new())?;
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

#[test]
fn a_gmail_history_id_that_expires_mid_catch_up_lists_again_from_the_start() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _environment = environment_lock();
    // 2026-10-06T12:00:00Z, in the first of three slices from 2026-10-05T18:00:00Z.
    let early = ("00000000000000c1", "1791288000000");
    // 2026-10-08T12:00:00Z: imported during the catch-up with its old date.
    let imported = ("00000000000000c2", "1791460800000");
    let spec = source_spec("gmail", "")?;

    let root = scratch("gmail-expired-catch-up")?;
    let server = FakeGoogle::start(vec![
        (
            "/gmail/v1/users/me/profile",
            json!({"emailAddress": "ada@example.com", "historyId": "4242"}),
        ),
        (
            "/gmail/v1/users/me/messages/00000000000000c1",
            gmail_message(early.0, early.1),
        ),
        (
            "/gmail/v1/users/me/messages?",
            json!({"messages": [{"id": early.0}]}),
        ),
    ])?;
    server.use_in_environment("ya29.gmail-test");
    let first = fetch_from(
        &root,
        "gmail",
        json!({}),
        &[],
        "2026-10-25T18:00:00Z",
        20 * 24,
    )?;
    let outcome = run_conformance(source::open(&spec, "gmail")?.as_ref(), &first);
    clear_google_environment();
    remove_scratch(&root)?;
    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let cursor = outcome
        .streams
        .get("me")
        .and_then(|stream| stream.cursor.clone())
        .context("the first slice proposed a cursor")?;

    // Gmail then drops history ID 4242, so no history will name the imported mail.
    let root = scratch("gmail-expired-catch-up")?;
    let server = FakeGoogle::start_answering(vec![
        (
            "/gmail/v1/users/me/history?startHistoryId=4242",
            404,
            support::fake_google::not_found("Requested entity was not found."),
        ),
        (
            "/gmail/v1/users/me/profile",
            200,
            json!({"emailAddress": "ada@example.com", "historyId": "4400"}).to_string(),
        ),
        (
            "/gmail/v1/users/me/messages/00000000000000c1",
            200,
            gmail_message(early.0, early.1).to_string(),
        ),
        (
            "/gmail/v1/users/me/messages/00000000000000c2",
            200,
            gmail_message(imported.0, imported.1).to_string(),
        ),
        (
            "/gmail/v1/users/me/messages?",
            200,
            json!({"messages": [{"id": early.0}, {"id": imported.0}]}).to_string(),
        ),
    ])?;
    server.use_in_environment("ya29.gmail-test");
    let second = fetch_from(
        &root,
        "gmail",
        json!({}),
        &[("me", &cursor)],
        "2026-10-25T19:00:00Z",
        20 * 24,
    )?;
    let outcome = run_conformance(source::open(&spec, "gmail")?.as_ref(), &second);
    clear_google_environment();
    remove_scratch(&root)?;

    assert!(!outcome.has_errors(), "{:#?}", outcome.streams);
    let pointers: Vec<&str> = outcome
        .records
        .iter()
        .map(|record| record.pointer.as_str())
        .collect();
    assert!(
        pointers.contains(&"gmail:00000000000000c2"),
        "the imported mail was never read: {pointers:?}"
    );
    assert_eq!(
        outcome
            .streams
            .get("me")
            .and_then(|stream| stream.cursor.clone()),
        Some("2026-10-05T18:00:00Z/2026-10-12T18:00:00Z#4400".to_owned())
    );
    Ok(())
}

#[test]
fn a_gmail_404_that_is_not_gmails_not_found_ends_the_stream_and_holds_its_cursor() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _environment = environment_lock();
    // Only Gmail's `notFound` says a message is gone. An empty 404 or one with no reason came
    // from something else, and skipping the message would move the cursor past mail still there.
    for (case, body) in [
        ("an empty body", String::new()),
        (
            "no reason",
            json!({"error": {"code": 404, "message": "Not Found"}}).to_string(),
        ),
    ] {
        let root = scratch("gmail-foreign-404")?;
        let server = FakeGoogle::start_answering(vec![
            (
                "/gmail/v1/users/me/history",
                200,
                json!({
                    "history": [{"id": "900", "messagesAdded": [
                        {"message": {"id": "bbbbbbbbbbbbbbbb"}}
                    ]}],
                    "historyId": "1000"
                })
                .to_string(),
            ),
            ("/gmail/v1/users/me/messages/bbbbbbbbbbbbbbbb", 404, body),
        ])?;
        server.use_in_environment("ya29.gmail-test");

        let spec = source_spec("gmail", "")?;
        let Request::Fetch(mut fetch) = fetch_request(&root, "gmail", "gmail", json!({}))? else {
            anyhow::bail!("fetch_request builds a fetch");
        };
        fetch
            .cursors
            .insert("me".to_owned(), "850@2026-10-24T00:00:00Z".to_owned());
        let request = Request::Fetch(fetch);
        let source = source::open(&spec, "gmail")?;
        let outcome = run_conformance(source.as_ref(), &request);

        clear_google_environment();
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
                .is_some_and(|error| error.contains("bbbbbbbbbbbbbbbb")),
            "{case}: {stream:?}"
        );
    }
    Ok(())
}

#[test]
fn a_gmail_message_dated_in_the_future_is_stored_and_the_cursor_moves() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let _environment = environment_lock();
    let root = scratch("gmail-future-dated")?;
    let server = FakeGoogle::start(vec![
        (
            "/gmail/v1/users/me/history",
            json!({
                "history": [
                    {"id": "900", "messagesAdded": [{"message": {"id": "eeeeeeeeeeeeeeee"}}]},
                    {"id": "950", "messagesAdded": [{"message": {"id": "aaaaaaaaaaaaaaaa"}}]}
                ],
                "historyId": "1000"
            }),
        ),
        (
            "/gmail/v1/users/me/messages/eeeeeeeeeeeeeeee",
            gmail_message("eeeeeeeeeeeeeeee", "4102444800000"),
        ),
        (
            "/gmail/v1/users/me/messages/aaaaaaaaaaaaaaaa",
            gmail_message("aaaaaaaaaaaaaaaa", "1792944000000"),
        ),
    ])?;
    server.use_in_environment("ya29.gmail-test");

    let spec = source_spec("gmail", "")?;
    let request = fetch_from(
        &root,
        "gmail",
        json!({}),
        &[("me", "850@2026-10-24T00:00:00Z")],
        "2026-10-25T18:00:00Z",
        24,
    )?;
    let outcome = run_conformance(source::open(&spec, "gmail")?.as_ref(), &request);
    clear_google_environment();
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
        outcome
            .streams
            .get("me")
            .and_then(|stream| stream.cursor.clone()),
        Some("1000@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn gmail_thread_resolution_works_without_a_slack_token_and_orders_messages() -> Result<()> {
    let _environment = environment_lock();
    let root = scratch("gmail-resolve")?;
    let server = FakeGoogle::start(vec![(
        "/gmail/v1/users/me/threads/cccccccccccccccc",
        json!({"messages": [
            {
                "id": "bbbbbbbbbbbbbbbb",
                "threadId": "cccccccccccccccc",
                "internalDate": "1792947600000",
                "payload": {
                    "headers": [{"name": "Subject", "value": "Second message"}],
                    "mimeType": "text/plain",
                    "body": {"data": "c2Vjb25kIEdtYWlsIG1lc3NhZ2U"}
                }
            },
            {
                "id": "aaaaaaaaaaaaaaaa",
                "threadId": "cccccccccccccccc",
                "internalDate": "1792944000000",
                "payload": {
                    "headers": [{"name": "Subject", "value": "First message"}],
                    "mimeType": "text/plain",
                    "body": {"data": "Zmlyc3QgR21haWwgbWVzc2FnZQ"}
                }
            }
        ]}),
    )])?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"gmail\"\nkind = \"gmail\"\n",
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args([
            "--json",
            "--memory",
            tree.to_str().context("tree path is not valid UTF-8")?,
            "resolve",
            "gmail:thread/cccccccccccccccc",
        ])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_GOOGLE_API_BASE", server.base())
        .env("CTX_CREDENTIAL_GOOGLE", "ya29.gmail-test")
        .env_remove("SLACK_TOKEN")
        .output()
        .context("running Gmail thread resolution")?;
    remove_scratch(&root)?;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout)?;
    let text = response
        .get("data")
        .and_then(|data| data.get("results"))
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(|result| result.get("text"))
        .and_then(Value::as_str)
        .context("Gmail thread resolution returned text")?;
    let first = text
        .find("first Gmail message")
        .context("first message present")?;
    let second = text
        .find("second Gmail message")
        .context("second message present")?;
    assert!(first < second);
    Ok(())
}

/// `gmail_message` as GitHub's notification mail: why GitHub sent it, and who acted.
fn github_mail(id: &str, reason: &str, sender: &str) -> Value {
    let mut message = gmail_message(id, "1792944000000");
    if let Some(headers) = message
        .pointer_mut("/payload/headers")
        .and_then(Value::as_array_mut)
    {
        headers.push(json!({"name": "X-GitHub-Reason", "value": reason}));
        headers.push(json!({"name": "X-GitHub-Sender", "value": sender}));
    }
    message
}

/// With `github_notification_rule = "eligible-only"`, `ctx fetch` stores GitHub's notification
/// mail only when it names or needs the GitHub source's person, or a person wrote on a thread
/// the person is in, whether the thread lists one reason or several; a bot's mail on that thread
/// is not stored. Control: without the key the same fetch stores every mail.
#[test]
fn a_github_notification_mail_is_stored_only_when_it_needs_the_person() -> Result<()> {
    let _environment = environment_lock();
    for ruled in [true, false] {
        let root = scratch(&format!("gmail-eligible-{ruled}"))?;
        // The fake answers the first route a request line holds, so each message comes before
        // the listing whose path it extends.
        let server = FakeGoogle::start(vec![
            (
                "/gmail/v1/users/me/profile",
                json!({"emailAddress": "ada@example.com", "historyId": "4242"}),
            ),
            (
                "/gmail/v1/users/me/messages/aaaaaaaaaaaaaaaa",
                github_mail("aaaaaaaaaaaaaaaa", "author", "ada"),
            ),
            (
                "/gmail/v1/users/me/messages/bbbbbbbbbbbbbbbb",
                github_mail("bbbbbbbbbbbbbbbb", "author", "example-implementer[bot]"),
            ),
            (
                "/gmail/v1/users/me/messages/dddddddddddddddd",
                github_mail("dddddddddddddddd", "comment; author", "ada"),
            ),
            (
                "/gmail/v1/users/me/messages/eeeeeeeeeeeeeeee",
                github_mail("eeeeeeeeeeeeeeee", "mention", "ada"),
            ),
            (
                "/gmail/v1/users/me/messages/ffffffffffffffff",
                github_mail("ffffffffffffffff", "subscribed", "ada"),
            ),
            (
                "/gmail/v1/users/me/messages",
                json!({"messages": [
                    {"id": "aaaaaaaaaaaaaaaa"},
                    {"id": "bbbbbbbbbbbbbbbb"},
                    {"id": "dddddddddddddddd"},
                    {"id": "eeeeeeeeeeeeeeee"},
                    {"id": "ffffffffffffffff"}
                ]}),
            ),
        ])?;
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
        let expected = if ruled {
            vec![
                "gmail:aaaaaaaaaaaaaaaa".to_owned(),
                "gmail:dddddddddddddddd".to_owned(),
                "gmail:eeeeeeeeeeeeeeee".to_owned(),
            ]
        } else {
            vec![
                "gmail:aaaaaaaaaaaaaaaa".to_owned(),
                "gmail:bbbbbbbbbbbbbbbb".to_owned(),
                "gmail:dddddddddddddddd".to_owned(),
                "gmail:eeeeeeeeeeeeeeee".to_owned(),
                "gmail:ffffffffffffffff".to_owned(),
            ]
        };
        assert_eq!(stored?, expected, "ruled: {ruled}");
    }
    Ok(())
}

/// The pointers of the records every window under `windows` holds, sorted.
fn window_pointers(windows: &std::path::Path) -> Result<Vec<String>> {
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
