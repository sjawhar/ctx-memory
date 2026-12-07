//! `ctx eligible --check` on a tree whose Gmail source rules GitHub's notification mail.

use super::*;

/// GitHub's notification mail of `sender`'s comment on a thread the person opened
/// (`X-GitHub-Reason: author`), as the Gmail source `mail` stores it, at `ts`.
fn own_thread_mail(pointer: &str, sender: &str, ts: &str) -> Value {
    let id = pointer.trim_start_matches("gmail:");
    json!({"source": "mail", "record": {"pointer": pointer, "stream": "inbox", "ts": ts,
        "label": "gmail", "author": "notifications@github.com",
        "thread": format!("gmail:thread/{id}"),
        "title": "Re: [example-org/tools] A crash on start (Issue #12)",
        "text": "Closed as completed.",
        "raw": {"id": id, "threadId": id, "payload": {"headers": [
            {"name": "X-GitHub-Reason", "value": "author"},
            {"name": "X-GitHub-Sender", "value": sender}]}}}})
}

/// A tree whose Gmail source rules GitHub's notification mail keeps a person's comment on a
/// thread the person opened, so `--expect-kept` naming that mail passes. Control: the same mail
/// from a bot fails the expectation.
#[test]
fn a_persons_comment_on_the_persons_own_thread_is_expected_kept() -> Result<()> {
    let pointer = "gmail:aaaaaaaaaaaaaaaa";
    let ts = "2026-10-25T11:30:00Z";
    let dropped = format!("wrongly dropped {pointer}");
    for (sender, code, line) in [
        ("ada", 0, "expected-kept: passed"),
        ("example-implementer[bot]", 1, dropped.as_str()),
    ] {
        let fixture = Fixture::new("check-own-thread", false)?;
        fixture.write(
            "tree/ctx.toml",
            &format!(
                "{}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\ngithub_notification_rule = \"eligible-only\"\n",
                config()
            ),
        )?;
        fixture.edit_records(|records| {
            records.push(own_thread_mail(pointer, sender, ts));
            Ok(())
        })?;
        fixture.edit_messages(|messages| {
            messages.push(json!({"pointer": pointer, "label": "gmail", "ts": ts,
                "author": "notifications@github.com", "is_reply": false, "thread": null,
                "excerpt": "Closed as completed.", "matches": []}));
            Ok(())
        })?;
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
