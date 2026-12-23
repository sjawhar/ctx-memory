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
