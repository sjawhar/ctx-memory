//! `ctx eligible --check` on a tree whose Gmail source rules GitHub's notification mail.

use super::*;

/// The share's window with a tree whose Gmail source `mail`, of pointer scheme `scheme`, rules
/// GitHub's notification mail.
fn ruled_mail_fixture(label: &str, scheme: &str) -> Result<Fixture> {
    let fixture = Fixture::new(label, false)?;
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\nscheme = \"{scheme}\"\ngithub_notification_rule = \"eligible-only\"\n",
            config()
        ),
    )?;
    Ok(fixture)
}

/// Adds to the window GitHub's notification mail `pointer`, sent by `sender` on a thread whose
/// `X-GitHub-Reason` is `reasons`, as the Gmail source `mail` stores it, and lists it as new.
fn add_mail(
    fixture: &Fixture,
    pointer: &str,
    reasons: &str,
    sender: &str,
    text: &str,
) -> Result<()> {
    let (scheme, id) = pointer.split_once(':').context("a mail pointer")?;
    let ts = "2026-10-25T11:30:00Z";
    fixture.edit_records(|records| {
        records.push(
            json!({"source": "mail", "record": {"pointer": pointer, "stream": "inbox",
            "ts": ts, "label": "gmail", "author": "notifications@github.com",
            "thread": format!("{scheme}:thread/{id}"),
            "title": "Re: [example-org/tools] A crash on start (Issue #12)",
            "text": text,
            "raw": {"id": id, "threadId": id, "payload": {"headers": [
                {"name": "X-GitHub-Reason", "value": reasons},
                {"name": "X-GitHub-Sender", "value": sender}]}}}}),
        );
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        messages.push(json!({"pointer": pointer, "label": "gmail", "ts": ts,
            "author": "notifications@github.com", "is_reply": false, "thread": null,
            "excerpt": text, "matches": []}));
        Ok(())
    })
}

/// A tree whose Gmail source rules GitHub's notification mail keeps a person's comment on a
/// thread the person opened, so `--expect-kept` naming that mail passes. Control: the same mail
/// from a bot fails the expectation.
#[test]
fn a_persons_comment_on_the_persons_own_thread_is_expected_kept() -> Result<()> {
    let pointer = "gmail:aaaaaaaaaaaaaaaa";
    let dropped = format!("wrongly dropped {pointer}");
    for (sender, code, line) in [
        ("ada", 0, "expected-kept: passed"),
        ("example-implementer[bot]", 1, dropped.as_str()),
    ] {
        let fixture = ruled_mail_fixture("check-own-thread", "gmail")?;
        add_mail(&fixture, pointer, "author", sender, "Closed as completed.")?;
        let kept = fixture.write("kept.txt", &format!("{pointer}\n"))?;
        let output = fixture.check(&["--expect-kept", &kept.display().to_string()])?;
        let printed = stdout(&output);
        assert_eq!(output.status.code(), Some(code), "{sender}: {printed}");
        assert!(
            printed.lines().any(|found| found.trim() == line),
            "{sender}: {printed}"
        );
    }
    Ok(())
}

/// GitHub's mail of a bot's review comment that names nobody, on a thread whose reasons list
/// `mention` (`mention; review_requested`), as GitHub mails it since 2026-12-01, from a Gmail
/// source that names its own scheme (`workmail`) and from one of the default (`gmail`). Under
/// either scheme the check judges the row as GitHub's notification mail (`rows notification-mail:
/// 1`), the rule drops it as `review-request-not-eligible`, and the check passes.
#[test]
fn a_bots_review_comment_on_a_thread_that_mentions_the_person_passes_the_check() -> Result<()> {
    for scheme in ["workmail", "gmail"] {
        let fixture = ruled_mail_fixture("check-bot-review-comment", scheme)?;
        add_mail(
            &fixture,
            &format!("{scheme}:bbbbbbbbbbbbbbbb"),
            "mention; review_requested",
            "example-reviewer[bot]",
            concat!(
                "@example-reviewer[bot] commented on this pull request.\n\n",
                "In src/lib.rs:\n\n> let unknown = read(path);\n\nThis read can fail; say which path."
            ),
        )?;
        let output = fixture.check(&[])?;
        let printed = stdout(&output);
        assert_eq!(output.status.code(), Some(0), "{scheme}: {printed}");
        for line in [
            "bots-kept-only-for-the-person: passed",
            "  rows notification-mail: 1",
            "  rows reason review-request-not-eligible: 1",
        ] {
            assert!(
                printed.lines().any(|found| found == line),
                "{scheme}: {printed}"
            );
        }
    }
    Ok(())
}

/// A bot's mail whose text names nobody, on an issue whose title, and so the mail's Subject,
/// names the person: the rule reads the text and drops it, and the check, reading the text too,
/// passes `mentions-kept`.
#[test]
fn a_bots_mail_whose_subject_alone_names_the_person_passes_the_check() -> Result<()> {
    let fixture = ruled_mail_fixture("check-subject-names-person", "gmail")?;
    let pointer = "gmail:cccccccccccccccc";
    add_mail(
        &fixture,
        pointer,
        "comment",
        "example-reviewer[bot]",
        "lint passed",
    )?;
    fixture.edit_records(|records| {
        let mail = records
            .iter_mut()
            .find(|record| is_record_of(record, pointer))
            .and_then(|record| record.get_mut("record"))
            .and_then(Value::as_object_mut)
            .context("the mail's record")?;
        mail.insert(
            "title".to_owned(),
            json!("Re: [example-org/tools] Ask @example-person about the crash (Issue #12)"),
        );
        Ok(())
    })?;
    let output = fixture.check(&[])?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    for line in [
        "mentions-kept: passed",
        "  rows reason notification-not-for-person: 1",
    ] {
        assert!(printed.lines().any(|found| found == line), "{printed}");
    }
    Ok(())
}
