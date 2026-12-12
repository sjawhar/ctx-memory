//! The thread readers judge a message by the eligibility rule `ctx pending` and `ctx eligible`
//! apply, GitHub's notification mail and the person's ASCII-only `@login` included: the thread
//! view of `ctx pending --threads` and `ctx delta --threads`, and `ctx thread`,
//! `ctx resolve --thread` and `ctx context --thread`, which read the thread from the store.

use super::threads::{data_of, pointers_of};
use super::*;

/// The Gmail thread of the three mails [`mail_window`] adds.
const MAIL_THREAD: &str = "gmail:thread/1111111111111111";

/// A person's comment on a thread the person opened (`X-GitHub-Reason: author`), naming nobody:
/// kept, as `thread-involves-person`.
const OWN_THREAD: &str = "gmail:aaaaaaaaaaaaaaaa";

/// A bot's mail on a thread whose reasons list `mention`, naming nobody: dropped, since the
/// thread's reasons do not say why GitHub sent this one mail.
const BOT_ON_A_MENTION: &str = "gmail:cccccccccccccccc";

/// A bot's mail that names `@example-perſon`, with a long s, which is not the person's ASCII
/// login: dropped.
const LONG_S: &str = "gmail:dddddddddddddddd";

/// The fixture's window with a tree whose Gmail source rules GitHub's notification mail and
/// whose context source takes `OPS-<n>` keys, and the three mails of [`MAIL_THREAD`], listed as
/// new.
fn mail_window() -> Result<Fixture> {
    let fixture = Fixture::new("thread-rule-mail", false)?;
    // A context source that answers nothing; the answer names the subjects ctx sent it.
    let stub = fixture.path("context-stub");
    support::write_executable(
        &stub,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"items\":[]}'\n",
    )?;
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\ngithub_notification_rule = \"eligible-only\"\n\n[context_source]\ncommand = ['{}']\ncallers = ['cycle@example.com']\nkey_pattern = 'OPS-[0-9]+'\n",
            config(),
            stub.display()
        ),
    )?;
    let mails = [
        (
            OWN_THREAD,
            "author",
            "ada",
            "Closed as completed, see OPS-71.",
        ),
        (
            BOT_ON_A_MENTION,
            "mention",
            "example-reviewer[bot]",
            "Lint passed for OPS-73.",
        ),
        (
            LONG_S,
            "comment",
            "example-reviewer[bot]",
            "cc @example-perſon on OPS-74",
        ),
    ];
    let line = |minute: usize, (pointer, reasons, sender, text): (&str, &str, &str, &str)| {
        let id = pointer.trim_start_matches("gmail:");
        let ts = format!("2026-10-25T11:{:02}:00Z", 30 + minute);
        let record = json!({"source": "mail", "record": {"pointer": pointer, "stream": "inbox",
            "ts": ts, "label": "gmail", "author": "notifications@github.com",
            "thread": MAIL_THREAD, "title": "Re: [example-org/tools] A crash on start (Issue #12)",
            "text": text, "raw": {"id": id, "threadId": "1111111111111111", "payload": {"headers": [
                {"name": "X-GitHub-Reason", "value": reasons},
                {"name": "X-GitHub-Sender", "value": sender}]}}}});
        let message = json!({"pointer": pointer, "label": "gmail", "ts": ts,
            "author": "notifications@github.com", "is_reply": false, "thread": MAIL_THREAD,
            "excerpt": text, "matches": []});
        (record, message)
    };
    let lines: Vec<_> = mails
        .into_iter()
        .enumerate()
        .map(|(at, mail)| line(at, mail))
        .collect();
    fixture.edit_records(|records| {
        records.extend(lines.iter().map(|(record, _)| record.clone()));
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        messages.extend(lines.iter().map(|(_, message)| message.clone()));
        Ok(())
    })?;
    Ok(fixture)
}

/// The `(pointer, verdict, reason)` of each row `ctx eligible --window` gives a mail.
fn mail_rows(judged: &Value) -> Vec<(String, String, String)> {
    judged
        .pointer("/data/windows/0/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|row| {
            row.get("pointer")
                .and_then(Value::as_str)
                .is_some_and(|pointer| pointer.starts_with("gmail:"))
        })
        .map(|row| {
            let text = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("pointer"), text("verdict"), text("reason"))
        })
        .collect()
}

/// What each thread reader answers of [`MAIL_THREAD`]: the new pointers of both views, the
/// stored messages of both views and of `ctx thread`, the messages `ctx resolve --thread`
/// answers with, and the subjects `ctx context --thread` sends.
type MailRead = (Value, Value, [Value; 3], Vec<String>, Value);

/// The thread readers keep exactly the mail the rule keeps, by the rule `ctx eligible` reads:
/// the person's comment on the person's own thread, which names nobody (`thread-involves-person`).
/// They leave out a bot's mail on a thread whose reasons list `mention` and a bot's mail that
/// names `@example-perſon`, so neither the views, the stored messages, `ctx resolve --thread`
/// nor `ctx context --thread` sees either.
#[test]
fn the_thread_readers_keep_the_mail_the_rule_keeps() -> Result<()> {
    let fixture = mail_window()?;
    let judged: Value = serde_json::from_slice(
        &fixture
            .ctx(&["--json", "eligible", "--window", WINDOW])?
            .stdout,
    )?;
    let pending = data_of(&fixture.ctx(&["--json", "pending", "--threads"])?)?;
    let delta = data_of(&fixture.ctx(&["--json", "delta", "--window", WINDOW, "--threads"])?)?;
    let shown = data_of(&fixture.ctx(&["--json", "thread", OWN_THREAD])?)?;
    let resolved = data_of(&fixture.ctx(&["--json", "resolve", "--thread", OWN_THREAD])?)?;
    let context = data_of(&fixture.ctx(&["--json", "context", "--thread", MAIL_THREAD])?)?;

    let mail_thread = |view: &Value| {
        view.get("threads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|thread| thread.get("thread_key") == Some(&json!(MAIL_THREAD)))
            .cloned()
            .unwrap_or_default()
    };
    let (in_pending, in_delta) = (mail_thread(&pending), mail_thread(&delta));
    let field = |thread: &Value, name: &str| thread.get(name).cloned().unwrap_or_default();
    let read: MailRead = (
        field(&in_pending, "new_pointers"),
        field(&in_delta, "new_pointers"),
        [
            field(&in_pending, "stored_messages"),
            field(&in_delta, "stored_messages"),
            shown
                .pointer("/threads/0/stored_messages")
                .cloned()
                .unwrap_or_default(),
        ],
        pointers_of(resolved.pointer("/results/0/records")),
        context.get("subjects").cloned().unwrap_or_default(),
    );
    let expected: MailRead = (
        json!([OWN_THREAD]),
        json!([OWN_THREAD]),
        [json!(1), json!(1), json!(1)],
        vec![OWN_THREAD.to_owned()],
        json!(["OPS-71"]),
    );
    // The rule's own reading, `ctx eligible`'s rows, beside the thread readers'.
    let rows = [
        (OWN_THREAD, "kept", "thread-involves-person"),
        (BOT_ON_A_MENTION, "dropped", "notification-not-for-person"),
        (LONG_S, "dropped", "notification-not-for-person"),
    ]
    .map(|(pointer, verdict, reason)| (pointer.to_owned(), verdict.to_owned(), reason.to_owned()));
    assert_eq!((mail_rows(&judged), read), (rows.to_vec(), expected));
    Ok(())
}
