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

/// A pull request a bot opened and a bot closed, with no word that names the person: the store
/// holds both messages, and the rule drops both.
const BOT_THREAD: &str = "github:example-org/tasks#9";

/// The bot's comment that closes [`BOT_THREAD`].
const BOT_CLOSING: &str = "github:example-org/tasks#9/comment/21";

/// The fixture's window with [`BOT_THREAD`]'s two messages added, listed as new.
fn bot_thread_window(label: &str) -> Result<Fixture> {
    let fixture = Fixture::new(label, false)?;
    let messages = [
        (
            BOT_THREAD,
            "pull_request",
            "example-implementer[bot]",
            "Adds the parser.",
            "2026-10-25T11:20:00Z",
        ),
        (
            BOT_CLOSING,
            "comment",
            "example-reviewer[bot]",
            "Closed without merging.",
            "2026-10-25T11:21:00Z",
        ),
    ];
    fixture.edit_records(|records| {
        records.extend(messages.iter().map(|(pointer, label, author, text, ts)| {
            json!({"source": "github", "record": {"pointer": pointer,
                "stream": "github:example-org/tasks", "ts": ts, "label": label, "author": author,
                "text": text, "raw": {"author_type": "Bot"}}})
        }));
        Ok(())
    })?;
    fixture.edit_messages(|listed| {
        listed.extend(messages.iter().map(|(pointer, label, author, text, ts)| {
            json!({"pointer": pointer, "label": label, "ts": ts, "author": author,
                "is_reply": false, "thread": null, "excerpt": text, "matches": []})
        }));
        Ok(())
    })?;
    Ok(fixture)
}

/// A GitHub item the store holds nothing of.
const UNSTORED: &str = "github:example-org/tasks#404";

/// The fixture's bot comment on its own thread that names the person, which the rule keeps.
const NAMED_BOT_COMMENT: &str = "github:example-org/tasks#7/comment/12";

/// `ctx thread` counts a thread's stored messages the rule drops beside the ones it keeps, so a
/// thread whose stored messages are all a bot's reads as stored, with none kept, and not as one
/// the store does not hold. `ctx resolve` answers each of its messages. Controls: the fixture's
/// own thread, whose person's comment and named bot comment are kept and whose plain bot comment
/// is dropped, by the rule `ctx eligible` reads; and an item the store holds nothing of.
#[test]
fn ctx_thread_counts_the_stored_messages_the_rule_drops() -> Result<()> {
    let fixture = bot_thread_window("thread-rule-dropped")?;
    let judged: Value = serde_json::from_slice(
        &fixture
            .ctx(&["--json", "eligible", "--window", WINDOW])?
            .stdout,
    )?;
    let verdict = |pointer: &str| {
        let row = judged
            .pointer("/data/windows/0/messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|row| row.get("pointer") == Some(&json!(pointer)))
            .cloned()
            .unwrap_or_default();
        (
            row.get("verdict").cloned().unwrap_or_default(),
            row.get("reason").cloned().unwrap_or_default(),
        )
    };
    let judged_as = |verdict: &str, reason: &str| (json!(verdict), json!(reason));
    assert_eq!(
        [
            BOT_THREAD,
            BOT_CLOSING,
            PERSON_COMMENT,
            NAMED_BOT_COMMENT,
            PLAIN_BOT_COMMENT
        ]
        .map(verdict),
        [
            judged_as("dropped", "bot"),
            judged_as("dropped", "bot"),
            judged_as("kept", "person"),
            judged_as("kept", "names-person"),
            judged_as("dropped", "bot"),
        ]
    );
    let resolved = data_of(&fixture.ctx(&["--json", "resolve", BOT_THREAD, BOT_CLOSING])?)?;
    let answered: Vec<(String, bool)> = resolved
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|result| {
            let pointer = result.get("pointer").and_then(Value::as_str);
            let text = result
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            (
                pointer.unwrap_or_default().to_owned(),
                text.contains(if pointer == Some(BOT_THREAD) {
                    "Adds the parser."
                } else {
                    "Closed without merging."
                }),
            )
        })
        .collect();
    assert_eq!(
        answered,
        [
            (BOT_THREAD.to_owned(), true),
            (BOT_CLOSING.to_owned(), true)
        ]
    );

    let shown =
        data_of(&fixture.ctx(&["--json", "thread", BOT_CLOSING, PERSON_COMMENT, UNSTORED])?)?;
    assert_eq!(
        shown.get("threads"),
        Some(&json!([
            {"input": BOT_CLOSING, "thread_key": BOT_THREAD, "stored_messages": 0,
                "dropped_messages": 2, "records": [], "streams": []},
            {"input": PERSON_COMMENT, "thread_key": "github:example-org/tasks#7",
                "stored_messages": 2, "dropped_messages": 1, "records": [],
                "streams": ["github:example-org/tasks"]},
            {"input": UNSTORED, "thread_key": UNSTORED, "stored_messages": 0,
                "dropped_messages": 0, "records": [], "streams": []},
        ]))
    );
    let printed = fixture.ctx(&["thread", BOT_THREAD])?;
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8(printed.stdout)?,
        format!("{BOT_THREAD}: {BOT_THREAD} (stored messages: 0 the eligibility rule keeps, 2 it drops)\n")
    );
    Ok(())
}

/// `ctx resolve --thread` of a thread whose stored messages the rule drops all answers with no
/// message and the number it drops, without asking the source: the store holds the thread, and
/// GitHub's source cannot resolve live, so asking it reported a source failure and exited 1.
/// A source asked to resolve gets its state directory first, so its absence shows no source was
/// asked. Controls: a thread with a kept message names no dropped messages, `--newest` included;
/// and a thread the store holds nothing of is still asked of its source.
#[test]
fn resolve_thread_names_the_messages_the_rule_drops_without_asking_the_source() -> Result<()> {
    let fixture = bot_thread_window("thread-rule-dropped-resolve")?;
    // The tree's state directory is `<CTX_STATE_DIR>/<tree id>`, the fixture's id `example`.
    let asked_github = fixture.path("state/example/sources/github");
    let dropped = json!([{"input": BOT_THREAD, "pointer": BOT_THREAD, "text": null,
        "records": [], "error": null, "dropped_messages": 2}]);
    for newest in [&[][..], &["--newest", "1"][..]] {
        let mut arguments = vec!["--json", "resolve", "--thread", BOT_THREAD];
        arguments.extend(newest);
        let resolved = fixture.ctx(&arguments)?;
        assert_eq!(
            data_of(&resolved)?.get("results"),
            Some(&dropped),
            "{newest:?}"
        );
    }
    let printed = fixture.ctx(&["resolve", "--thread", BOT_THREAD])?;
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8(printed.stdout)?,
        format!("{BOT_THREAD}\n  (stored messages of this thread: 2, all of which the eligibility rule drops)\n\n")
    );
    assert!(!asked_github.exists(), "a source was asked");

    let kept = data_of(&fixture.ctx(&["--json", "resolve", "--thread", PERSON_COMMENT])?)?;
    let newest = data_of(&fixture.ctx(&[
        "--json",
        "resolve",
        "--thread",
        PERSON_COMMENT,
        "--newest",
        "1",
    ])?)?;
    let fields = |answer: &Value| {
        answer
            .pointer("/results/0")
            .and_then(Value::as_object)
            .map(|result| result.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    assert_eq!(
        (
            pointers_of(kept.pointer("/results/0/records")),
            fields(&kept),
            pointers_of(newest.pointer("/results/0/records")),
            newest.pointer("/results/0/omitted_messages").cloned(),
            fields(&newest),
        ),
        (
            vec![PERSON_COMMENT.to_owned(), NAMED_BOT_COMMENT.to_owned()],
            ["error", "input", "pointer", "records", "text"]
                .map(str::to_owned)
                .to_vec(),
            vec![NAMED_BOT_COMMENT.to_owned()],
            Some(json!(1)),
            [
                "error",
                "input",
                "omitted_messages",
                "pointer",
                "records",
                "text"
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    );
    assert!(!asked_github.exists(), "a source was asked");

    let asked = fixture.ctx(&["--json", "resolve", "--thread", UNSTORED])?;
    assert_eq!(asked.status.code(), Some(1), "{asked:?}");
    let answer: Value = serde_json::from_slice(&asked.stdout)?;
    assert!(
        answer
            .pointer("/data/results/0/error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.starts_with("source github resolve failed")),
        "{answer}"
    );
    assert!(asked_github.is_dir(), "the source was not asked");
    Ok(())
}

/// GitHub's notification mail, the other scheme the rule judges: a mail thread the store holds
/// whose mails the rule drops all counts them as dropped. Gmail's source resolves live, so
/// `ctx resolve --thread` still asks it, for mail of the thread the store does not hold yet: the
/// source gets its state directory. With no Google credential, as a server may run, that live
/// call fails, and the answer is still the stored thread's: no message, the dropped count, the
/// failure as `live_error` and not as the answer's error, and exit 0. Control: `ctx thread` alone
/// asks no source. The Google credential's variables are removed, so the test never reaches
/// Gmail.
#[test]
fn a_mail_thread_the_rule_drops_all_is_asked_of_gmail_and_answered_from_the_store() -> Result<()> {
    let fixture = mail_window()?;
    let own = |value: &Value, field: &str| {
        value.pointer(field).and_then(Value::as_str) == Some(OWN_THREAD)
    };
    fixture.edit_records(|records| {
        records.retain(|line| !own(line, "/record/pointer"));
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        messages.retain(|message| !own(message, "/pointer"));
        Ok(())
    })?;
    let asked_mail = fixture.path("state/example/sources/mail");
    let shown = data_of(&fixture.ctx(&["--json", "thread", BOT_ON_A_MENTION])?)?;
    assert_eq!(
        shown.pointer("/threads/0"),
        Some(
            &json!({"input": BOT_ON_A_MENTION, "thread_key": MAIL_THREAD,
            "stored_messages": 0, "dropped_messages": 2, "records": [], "streams": []})
        )
    );
    assert!(!asked_mail.exists(), "ctx thread asked the Gmail source");

    let asked = fixture
        .ctx_command()
        .args(["--json", "resolve", "--thread", MAIL_THREAD])
        .env_remove("CTX_SECRET_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE_FILE")
        .output()?;
    assert_eq!(asked.status.code(), Some(0), "{asked:?}");
    let mut result = data_of(&asked)?
        .pointer("/results/0")
        .cloned()
        .context("one result")?;
    let live_error = result
        .as_object_mut()
        .and_then(|result| result.remove("live_error"))
        .unwrap_or_default();
    assert!(
        live_error.as_str().is_some_and(
            |error| error.starts_with("source mail resolve failed: no credential named google")
        ),
        "{live_error}"
    );
    assert_eq!(
        result,
        json!({"input": MAIL_THREAD, "pointer": MAIL_THREAD, "text": null, "records": [],
            "error": null, "dropped_messages": 2})
    );
    let printed = fixture
        .ctx_command()
        .args(["resolve", "--thread", MAIL_THREAD])
        .env_remove("CTX_SECRET_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE_FILE")
        .output()?;
    assert!(printed.status.success(), "{printed:?}");
    let printed = String::from_utf8(printed.stdout)?;
    assert!(
        printed.starts_with(&format!(
            "{MAIL_THREAD}\n  (stored messages of this thread: 2, all of which the eligibility rule drops)\n  (asking the source live failed: source mail resolve failed: no credential named google"
        )),
        "{printed}"
    );
    assert!(asked_mail.is_dir(), "the Gmail source was not asked");
    Ok(())
}
