//! Mail the deployment withholds by the content net: its keys, terms and addresses.

use super::fixtures::*;

/// A message whose subject is `subject` and whose text is `text`.
fn subject(id: &str, subject: &str, text: &str) -> Result<Value> {
    Ok(with(
        message(id, "2026-10-25T16:00:00Z", text)?,
        "subject",
        json!(subject),
    ))
}

/// A message with no plain text and `html` as its HTML, as `FULL_CONTENT` gives it, so its
/// record's text is the HTML with its tags taken out and its entities decoded.
fn html_only(id: &str, html: &str) -> Result<Value> {
    Ok(with(
        without(message(id, "2026-10-25T16:00:00Z", "")?, "plaintextBody"),
        "htmlBody",
        json!(html),
    ))
}

/// Mail whose text names an excluded key is stored on no path (the listing, and a resolve of the
/// message and of its thread): an issue (`SYNTH-12`) in its subject or its text, a link
/// (`dispatch://SYNTH`) in its HTML, the file name of an attachment, and, in mail that is HTML
/// alone, an issue that markup (`SYNTH<b>-12</b>`) or an entity (`SYNTH&#45;12`) splits, which
/// the record's text joins. An issue of another key is kept. Control: with no key configured,
/// every path stores them all.
#[test]
fn mail_that_names_an_excluded_key_is_not_stored_on_any_path() -> Result<()> {
    let messages = [
        subject("00000000000000e1", "Re: SYNTH-12 rollout", "plan")?,
        subject("00000000000000e2", "Weekly notes", "see SYNTH-12")?,
        html_only(
            "00000000000000e3",
            r#"<a href="dispatch://SYNTH/artifact/plan">the plan</a>"#,
        )?,
        with(
            subject("00000000000000e4", "Report", "attached")?,
            "attachments",
            json!([{"id": "att-1", "mimeType": "application/pdf", "filename": "SYNTH-12 report.pdf", "partId": "1"}]),
        ),
        html_only("00000000000000e5", "<p>SYNTH<b>-12</b> rollout</p>")?,
        html_only("00000000000000e6", "<p>SYNTH&#45;12 rollout</p>")?,
        subject("00000000000000e7", "INFRA-12 rollout", "SYNTHB-4")?,
    ];
    let stored = stored_on_each_path(&json!({"exclude_keys": ["SYNTH"]}), &messages)?;
    assert_each_path_stores(&stored, &["00000000000000e7"], "SYNTH excluded");
    let stored = stored_on_each_path(&json!({}), &messages)?;
    assert_each_path_stores(
        &stored,
        &[
            "00000000000000e1",
            "00000000000000e2",
            "00000000000000e3",
            "00000000000000e4",
            "00000000000000e5",
            "00000000000000e6",
            "00000000000000e7",
        ],
        "no key excluded",
    );
    Ok(())
}

/// In mail that is HTML alone, a block or line-break tag reads as a line break and an inline tag
/// as nothing: a key in the paragraph after `Notes`, or after a `<br>`, `<center>`, `<section>`,
/// `<dt>` or `<header>`, and a phrase split over a `<br>` or two `<article>`s, are named, so the
/// message is stored on no path. Control: the same mail naming another key or phrase is stored
/// on every path.
#[test]
fn html_mail_whose_blocks_name_a_key_or_phrase_is_not_stored_on_any_path() -> Result<()> {
    let config = json!({"exclude_keys": ["SYNTH"], "exclude_terms": ["Project Falcon"]});
    for (key, phrase, withheld) in [("SYNTH", "Falcon", true), ("SYNTHB", "Falconer", false)] {
        let split = |tag: &str| format!("<{tag}>Notes</{tag}><{tag}><b>{key}</b>-12</{tag}>");
        let messages = [
            html_only(
                "00000000000000a1",
                &format!("<p>Notes</p><p><b>{key}</b>-12</p>"),
            )?,
            html_only("00000000000000a2", &format!("Notes<br><b>{key}</b>-12"))?,
            html_only("00000000000000a3", &format!("Project<br>{phrase} weekly"))?,
            html_only("00000000000000a4", &split("center"))?,
            html_only("00000000000000a5", &split("section"))?,
            html_only("00000000000000a6", &split("dt"))?,
            html_only(
                "00000000000000a7",
                &format!("<header>Notes</header><footer><b>{key}</b>-12</footer>"),
            )?,
            html_only(
                "00000000000000a8",
                &format!("<article>Project</article><article>{phrase} weekly</article>"),
            )?,
        ];
        let stored = stored_on_each_path(&config, &messages)?;
        let all = [
            "00000000000000a1",
            "00000000000000a2",
            "00000000000000a3",
            "00000000000000a4",
            "00000000000000a5",
            "00000000000000a6",
            "00000000000000a7",
            "00000000000000a8",
        ];
        assert_each_path_stores(&stored, if withheld { &[] } else { &all }, key);
    }
    Ok(())
}

/// Mail an excluded address takes part in is stored on no path, though it names no key: as its
/// sender in any case, among its `To`, `Cc` or `Bcc` recipients, or written into the name Google
/// gives another address, as a relay such as Google Groups writes the sender it carries
/// (`'outside@partner.example' via Synth`). Mail between public addresses is kept. Control: with
/// no address configured, every path stores them all.
#[test]
fn mail_an_excluded_address_takes_part_in_is_not_stored_on_any_path() -> Result<()> {
    let plain = |id: &str| message(id, "2026-10-25T16:00:00Z", "first");
    let messages = [
        with(
            plain("00000000000000d1")?,
            "sender",
            json!("Outside@Partner.example"),
        ),
        with(
            plain("00000000000000d2")?,
            "toRecipients",
            json!(["ada@example.org", "outside@partner.example"]),
        ),
        with(
            plain("00000000000000d3")?,
            "ccRecipients",
            json!(["outside@partner.example"]),
        ),
        with(
            plain("00000000000000d4")?,
            "bccRecipients",
            json!(["outside@partner.example"]),
        ),
        with(
            with(
                plain("00000000000000d5")?,
                "sender",
                json!("synth@example.org"),
            ),
            "addressDisplayNames",
            json!([{"emailAddress": "synth@example.org", "displayName": "'outside@partner.example' via Synth"}]),
        ),
        with(
            plain("00000000000000d6")?,
            "addressDisplayNames",
            json!([{"emailAddress": "ada@example.org", "displayName": "Ada"}]),
        ),
    ];
    let config = json!({"exclude_emails": ["outside@partner.example"]});
    let stored = stored_on_each_path(&config, &messages)?;
    assert_each_path_stores(&stored, &["00000000000000d6"], "the address excluded");
    let stored = stored_on_each_path(&json!({}), &messages)?;
    assert_each_path_stores(
        &stored,
        &[
            "00000000000000d1",
            "00000000000000d2",
            "00000000000000d3",
            "00000000000000d4",
            "00000000000000d5",
            "00000000000000d6",
        ],
        "no address excluded",
    );
    Ok(())
}

/// Mail that names no key or link, but a private repository as `owner/name` (or in a GitHub
/// URL) or the project's name, is stored on no path. A public repository of the same owner and
/// a public phrase are kept, and so is mail that names the repository's bare name. Control: with
/// no term configured, every path stores them all.
#[test]
fn mail_that_names_a_repository_or_the_projects_name_is_not_stored_on_any_path() -> Result<()> {
    let messages = [
        subject(
            "00000000000000b1",
            "Review example-org/synth before Friday",
            "first",
        )?,
        subject(
            "00000000000000b2",
            "https://github.com/Example-Org/Synth/pull/3",
            "first",
        )?,
        subject("00000000000000b3", "Project Falcon kickoff", "first")?,
        subject(
            "00000000000000b4",
            "Review example-org/public-repo",
            "first",
        )?,
        subject("00000000000000b5", "Quarterly plan", "first")?,
        subject("00000000000000b6", "the synth notes", "first")?,
    ];
    let config = json!({
        "exclude_repositories": ["example-org/synth"],
        "exclude_terms": ["Project Falcon"]
    });
    let stored = stored_on_each_path(&config, &messages)?;
    assert_each_path_stores(
        &stored,
        &["00000000000000b4", "00000000000000b5", "00000000000000b6"],
        "the terms excluded",
    );
    let stored = stored_on_each_path(&json!({}), &messages)?;
    assert_each_path_stores(
        &stored,
        &[
            "00000000000000b1",
            "00000000000000b2",
            "00000000000000b3",
            "00000000000000b4",
            "00000000000000b5",
            "00000000000000b6",
        ],
        "no term excluded",
    );
    Ok(())
}

/// Each message a fetch withholds is logged to standard error by its reason, its key when a key
/// withheld it, and its pointer, and never by its subject, file name or address; no warning of
/// the window names it. Control: a message the net does not withhold is logged by nothing.
#[test]
fn a_withheld_message_is_logged_by_key_and_pointer_and_never_warned_of() -> Result<()> {
    let titled = with(
        subject("00000000000000e1", "SYNTH-12 secret roadmap", "plan")?,
        "attachments",
        json!([{"id": "att-1", "mimeType": "application/pdf", "filename": "secret-roadmap.pdf", "partId": "1"}]),
    );
    let addressed = with(
        with(
            message("00000000000000e2", "2026-10-25T16:00:00Z", "first")?,
            "sender",
            json!("outside@partner.example"),
        ),
        "addressDisplayNames",
        json!([{"emailAddress": "outside@partner.example", "displayName": "Out Side"}]),
    );
    let kept = message("00000000000000e3", "2026-10-25T16:00:00Z", "first")?;
    let api = FakeGmailApi::listing(&[titled, addressed, kept])?;
    let mut request = fetch_request(None)?;
    request.config = json!({
        "exclude_keys": ["SYNTH"],
        "exclude_emails": ["outside@partner.example"]
    });
    crate::source::content_net::tests::take_logged();
    let messages = run_fetch(&api, &request)?;
    let logged = crate::source::content_net::tests::take_logged();
    assert_eq!(pointers(&messages), ["gmail:00000000000000e3"]);
    assert_eq!(
        logged,
        [
            r#"{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"gmail:00000000000000e1"}"#,
            r#"{"event":"withheld","reason":"private-address","pointer":"gmail:00000000000000e2"}"#,
        ]
    );
    for line in &logged {
        for private in ["secret", "roadmap", "outside", "partner"] {
            assert!(!line.contains(private), "{line}");
        }
    }
    let warned = messages.iter().any(|message| {
        matches!(message, Message::Warning { message, .. }
            if message.contains("00000000000000e1") || message.contains("00000000000000e2"))
    });
    assert!(!warned, "{messages:?}");
    Ok(())
}

/// The configuration that excludes the address the tests of the full headers name.
fn address_excluded() -> Value {
    json!({"exclude_emails": ["outside@partner.example"]})
}

/// The line the content net logs for message `id`, whose headers could not be read.
fn withheld_unread(id: &str) -> String {
    format!(r#"{{"event":"withheld","reason":"headers-unread","pointer":"gmail:{id}"}}"#)
}

/// Mail that names an excluded address only in a header Google's fields leave out is stored on no
/// path: who sent it for another, where its replies or bounces go, whom it was delivered to, who
/// sent it again, whom a list or a relay took it from, and the list whose address it is. Control:
/// the same headers naming another address, and the excluded one in a header that names no one
/// who takes part, are stored on every path; and with no address excluded no path asks for the
/// headers.
#[test]
fn an_address_in_any_address_header_is_stored_on_no_path() -> Result<()> {
    let id = "00000000000000c1";
    let mail = [message(id, "2026-10-25T16:00:00Z", "first")?];
    let [plain] = &mail;
    let mailbox = |line: &str| -> Result<FakeGmailApi> {
        Ok(FakeGmailApi {
            raw: BTreeMap::from([(id.to_owned(), raw_with(plain, &[line]))]),
            ..FakeGmailApi::listing(&mail)?
        })
    };
    for line in [
        "Sender: outside@partner.example",
        "Reply-To: \"Out Side\" <Outside@Partner.example>",
        "Reply-To: ada@example.org,\r\n\toutside@partner.example",
        "Delivered-To: outside@partner.example",
        "Return-Path: <outside@partner.example>",
        "Resent-From: outside@partner.example",
        "Resent-To: outside@partner.example",
        "resent-cc: outside@partner.example",
        "X-Original-From: Out Side <outside@partner.example>",
        "X-Original-To: outside@partner.example",
        "X-Original-Sender: outside@partner.example",
        "List-Id: Out Side <Outside.partner.example>",
        "List-Id: outside@partner.example <all.lists.example>",
    ] {
        let api = mailbox(line)?;
        crate::source::content_net::tests::take_logged();
        let stored = stored_on_each_path_of(&address_excluded(), &api, &mail)?;
        let logged = crate::source::content_net::tests::take_logged();
        assert_each_path_stores(&stored, &[], line);
        let want =
            format!(r#"{{"event":"withheld","reason":"private-address","pointer":"gmail:{id}"}}"#);
        assert_eq!(logged, vec![want; 3], "{line}");

        let other = line.to_lowercase().replace("outside", "inside");
        let stored = stored_on_each_path_of(&address_excluded(), &mailbox(&other)?, &mail)?;
        assert_each_path_stores(&stored, &[id], &other);

        let api = mailbox(line)?;
        let stored = stored_on_each_path_of(&json!({"exclude_keys": ["SYNTH"]}), &api, &mail)?;
        assert_each_path_stores(&stored, &[id], "no address excluded");
        assert!(
            !api.calls().iter().any(|call| call.starts_with("raw ")),
            "{:?}",
            api.calls()
        );
    }
    let api = mailbox("Subject: ask outside@partner.example")?;
    let stored = stored_on_each_path_of(&address_excluded(), &api, &mail)?;
    assert_each_path_stores(&stored, &[id], "a header that names no one who takes part");
    Ok(())
}

/// While an address is excluded, mail whose headers Gmail refuses, or gives in no form that
/// reads as a message, is stored on no path, since an address may stand in what was not read. A
/// fetch logs each by its pointer, records each by its id and why in the window's warnings, with
/// a count, and its cursor names them as seen. Control: mail whose headers read is stored beside them; and with
/// no address excluded, every path stores them all and nothing is said.
#[test]
fn mail_whose_headers_cannot_be_read_is_withheld_recorded_and_counted() -> Result<()> {
    let [refused, unreadable, read] = ["00000000000000f1", "00000000000000f2", "00000000000000f3"];
    let mail = [
        message(refused, "2026-10-25T17:10:00Z", "first")?,
        message(unreadable, "2026-10-25T17:20:00Z", "second")?,
        message(read, "2026-10-25T17:30:00Z", "third")?,
    ];
    let mailbox = || -> Result<FakeGmailApi> {
        Ok(FakeGmailApi {
            raw: BTreeMap::from([(unreadable.to_owned(), "no headers here".to_owned())]),
            raw_refused: BTreeSet::from([refused.to_owned()]),
            ..FakeGmailApi::listing(&mail)?
        })
    };
    let stored = stored_on_each_path_of(&address_excluded(), &mailbox()?, &mail)?;
    assert_each_path_stores(&stored, &[read], "an address excluded");
    let without_addresses = json!({"exclude_keys": ["SYNTH"]});
    let stored = stored_on_each_path_of(&without_addresses, &mailbox()?, &mail)?;
    assert_each_path_stores(&stored, &[refused, unreadable, read], "no address excluded");

    for (config, logged_want, counted) in [
        (
            address_excluded(),
            vec![withheld_unread(refused), withheld_unread(unreadable)],
            true,
        ),
        (without_addresses, Vec::new(), false),
    ] {
        let mut request = fetch_request(None)?;
        request.config = config.clone();
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&mailbox()?, &request)?;
        let logged = crate::source::content_net::tests::take_logged();
        assert_eq!(logged, logged_want, "{config}");
        assert_eq!(
            stream_end(&messages),
            Some((
                StreamStatus::Ok,
                Some(format!(
                    "2026-10-25T18:00:00Z;{refused},{unreadable},{read}"
                ))
            )),
            "{config}"
        );
        let warned = warnings(&messages);
        if counted {
            assert_eq!(
                warned,
                [
                    format!("Gmail message {refused} was withheld: exclusions set; RAW refused; headers beyond From/To/Cc/Bcc unread"),
                    format!("Gmail message {unreadable} was withheld: exclusions set; RAW answer is no message; headers beyond From/To/Cc/Bcc unread"),
                    "2 message(s) were withheld because an exclusion could not be checked: 0 for their threads and 2 for their headers, whose raw text Google refused for 1; a warning names each, for a resolve to take once it can be checked".to_owned(),
                ],
            );
        } else {
            assert_eq!(warned, [] as [String; 0]);
        }
    }
    Ok(())
}

/// Through Gmail's MCP server the headers are asked for with `RAW`. What Google says of the
/// message itself, that it is more than its body (`INVALID_ARGUMENT`) or that it is gone, is a
/// refusal; an answer with no `raw` is an empty text, which reads as no message; any other error
/// is the call's and stops the fetch.
#[test]
fn a_refusal_of_the_raw_message_is_told_from_a_failed_call() -> Result<()> {
    use crate::api::google::fake_google::{FakeGoogle, McpReply, McpRoute};
    use crate::api::google::{Mcp, Product, Usage};

    let refusal = |code: i64, status: &str| McpReply::ToolError {
        text: "Request contains an invalid argument.".to_owned(),
        google_error: Some(json!({"code": code, "status": status, "message": status})),
    };
    let text = "From: ada@example.org\r\n\r\nfirst";
    for (reply, want) in [
        (
            McpReply::Structured(json!({"id": "m1", "raw": text})),
            Some(Some(text)),
        ),
        (McpReply::Structured(json!({"id": "m1"})), Some(Some(""))),
        (refusal(400, "INVALID_ARGUMENT"), Some(None)),
        (refusal(404, "NOT_FOUND"), Some(None)),
        (refusal(403, "PERMISSION_DENIED"), None),
    ] {
        let case = format!("{reply:?}");
        let server = FakeGoogle::start_mcp(vec![McpRoute::new("gmail", "get_message", reply)])?;
        let dir = tempfile::tempdir()?;
        let api = McpGmailApi::new(Mcp::for_test(
            Product::Gmail,
            server.base(),
            "ya29.test",
            "0123456789ab",
            Usage::new(dir.path().to_path_buf(), "gmail".to_owned()),
            || DateTime::from_timestamp(1_792_951_200, 0).unwrap_or_default(),
        ));
        assert_eq!(
            api.raw("m1").ok(),
            want.map(|raw| raw.map(str::to_owned)),
            "{case}"
        );
        let calls = server.mcp_calls()?;
        assert_eq!(
            calls.first().map(|call| &call.arguments),
            Some(&json!({"messageId": "m1", "messageFormat": "RAW"})),
            "{case}"
        );
    }
    Ok(())
}
