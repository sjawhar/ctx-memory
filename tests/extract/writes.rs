//! What `ctx extract` writes: a new record linked from its container's index page, which a
//! first record creates and links from `index.md`; a `409` on linking pages alone applied again
//! with no new call; a record changed since the unit was read, which builds the unit again; a
//! new path another thread took, refused back to the model; a server error on the send, which
//! holds that thread only; and a verdict applied twice that writes nothing the second time.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{
    answered, extract_lines, outcome, question_thread, slack, summary_field, World, QUESTION,
    ROOT_Q, W1,
};

/// A pull request that waits on a review, the review itself, and the record that asks for it.
const PULL: &str = "github:example-org/widgets#9";
const REVIEW: &str = "github:example-org/widgets#9/review/9001";
const REVIEW_QUESTION: &str = "questions/widgets-9-review.md";
const REVIEW_TEXT: &str = "---\ntype: question\nstatus: open\ntitle: Does Ada review the widget pull request?\nquestion: Does Ada review the widget pull request?\nrevisit_by: 2026-11-13\nowner: Ada\nquotes:\n  - quote: \"@ada, could you review this pull request before the release?\"\n    source: \"github:example-org/widgets#9\"\n    tier: 2\n---\nAsked on the pull request.\n";

/// A colleague's promise, in a channel no index page links yet.
const PROMISE: &str = "slack:C0EXAMPLE03/1793200000.000100";
const PROMISE_QUOTE: &str = "I will publish the release notes by November 6";
const COMMITMENT: &str = "commitments/publish-release-notes.md";
const PAGE: &str = "indexes/slack-C0EXAMPLE03.md";

/// A colleague's promise in a channel the tree has no record of.
fn promise_thread(world: &World) -> Result<()> {
    world.window(
        W1,
        &[(
            "slack",
            slack(
                PROMISE,
                "2026-10-30T09:00:00Z",
                "Kim Lee",
                "U0KIM",
                "I will publish the release notes by November 6, once the build is green.",
            ),
        )],
    )
}

/// The answer that mints the promise's commitment.
fn minted() -> Value {
    json!({
        "records": [],
        "new_records": [{
            "key": "publish-release-notes", "type": "commitment",
            "title": "Kim Lee publishes the release notes",
            "item": "Publish the release notes.",
            "owner": "Kim Lee", "owner_note": null, "date": "2026-11-06",
            "waiting_on": [], "state": "open",
            "quotes": [{"pointer": PROMISE, "quote": PROMISE_QUOTE}]
        }],
        "dispositions": []
    })
}

/// The first record of a container lands with its index page, `type: index` with a `title`,
/// and the change links that page from `index.md`, guarded by `index.md`'s hash. Control: the
/// same records without the `index.md` line are refused by the server as an orphan.
#[test]
fn the_first_record_of_a_new_container_creates_its_index_page_and_links_it_from_index_md(
) -> Result<()> {
    let mut world = World::new("extract-first-of-container")?;
    promise_thread(&world)?;
    world.start()?;

    let (status, refused) = world.post(
        "/v1/records/change",
        &json!({
            "deletes": [],
            "puts": [
                {"path": COMMITMENT, "expect_sha256": "absent", "content": format!(
                    "---\ntype: commitment\nstatus: open\ntitle: Kim Lee publishes the release notes\nwhat: Publish the release notes.\ndue: 2026-11-06\nowner: Kim Lee\nquotes:\n  - quote: \"{PROMISE_QUOTE}\"\n    source: \"{PROMISE}\"\n    tier: 2\n---\nPublish the release notes.\n"
                )},
                {"path": PAGE, "expect_sha256": "absent", "content": "---\ntype: index\ntitle: \"Slack C0EXAMPLE03: records the thread ingest added\"\n---\n# Slack C0EXAMPLE03: records the thread ingest added\n\n- [[commitments/publish-release-notes]] — Kim Lee publishes the release notes\n"}
            ],
            "session": "control"
        }),
    )?;
    assert_eq!(status, 422, "{refused}");
    assert!(
        refused.to_string().contains("orphan") && refused.to_string().contains(PAGE),
        "{refused}"
    );

    world.model.answer(&minted())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "written");
    assert_eq!(summary_field(&output, PROMISE, "puts")?, "3");
    let page = world.read(PAGE)?;
    assert!(
        page.starts_with("---\ntype: index\ntitle: \"Slack C0EXAMPLE03: records the thread ingest added\"\n---\n"),
        "{page}"
    );
    assert!(
        page.ends_with(
            "\n- [[commitments/publish-release-notes]] — Kim Lee publishes the release notes\n"
        ),
        "{page}"
    );
    let index = world.read("index.md")?;
    assert!(
        index.ends_with("- [[indexes/slack-C0EXAMPLE03]]\n"),
        "{index}"
    );
    let record = world.read(COMMITMENT)?;
    assert!(record.contains("\nowner: \"Kim Lee\"\n"), "{record}");
    assert!(record.contains("\ndue: 2026-11-06\n"), "{record}");
    assert!(
        record.contains(&format!(
            "  - quote: \"{PROMISE_QUOTE}\"\n    source: \"{PROMISE}\"\n    tier: 2\n"
        )),
        "{record}"
    );
    Ok(())
}

/// A `409` on `index.md` alone, from another thread's change between the read and the write,
/// is applied again on the page as it now stands, with no new call.
#[test]
fn a_409_on_index_md_alone_reapplies_with_no_new_request() -> Result<()> {
    let mut world = World::new("extract-409-index")?;
    promise_thread(&world)?;
    world.start()?;
    world.model.hook(Some(
        world.edit_hook("index.md", "The release team keeps its notes here.")?,
    ))?;
    world.model.answer(&minted())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "written");
    let index = world.read("index.md")?;
    assert!(
        index.contains("\nThe release team keeps its notes here.\n"),
        "{index}"
    );
    assert!(
        index.ends_with("- [[indexes/slack-C0EXAMPLE03]]\n"),
        "{index}"
    );
    Ok(())
}

/// A record another thread changed while the model answered comes back from `record show`
/// with a `sha256` other than the unit's: the unit is built again and called once more, and
/// the change lands on the record as it now stands. Control: a build that writes over the
/// changed record loses the other thread's line.
#[test]
fn a_record_changed_since_the_unit_was_read_builds_the_unit_again_once() -> Result<()> {
    let mut world = World::new("extract-changed-record")?;
    question_thread(&world)?;
    world.start()?;
    world
        .model
        .hook(Some(world.edit_hook(QUESTION, "Also asked in standup.")?))?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    assert_eq!(outcome(&output, ROOT_Q)?, "written");
    let record = world.read(QUESTION)?;
    assert!(record.contains("\nAlso asked in standup.\n"), "{record}");
    assert!(record.contains("\nstatus: answered\n"), "{record}");
    Ok(())
}

/// A second difference holds the thread: no write, no entry, and the record keeps the other
/// thread's text.
#[test]
fn a_record_changed_twice_holds_the_thread_with_no_write() -> Result<()> {
    let mut world = World::new("extract-changed-twice")?;
    question_thread(&world)?;
    world.start()?;
    world
        .model
        .hook(Some(world.edit_hook(QUESTION, "Also asked in standup.")?))?;
    world
        .model
        .hook(Some(world.edit_hook(QUESTION, "And in the weekly sync.")?))?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    assert_eq!(outcome(&output, ROOT_Q)?, "held");
    assert_eq!(world.entry(ROOT_Q)?, None);
    let record = world.read(QUESTION)?;
    assert!(record.contains("\nstatus: open\n"), "{record}");
    assert!(record.contains("\nAnd in the weekly sync.\n"), "{record}");
    Ok(())
}

/// Another thread's older promise, in a channel of its own, which the promise thread's
/// commitment path collides with.
const OLDER: &str = "slack:C0EXAMPLE04/1793300000.000100";

/// The commitment another thread writes at the path the answer mints, citing its own channel.
fn older_commitment() -> String {
    format!(
        "---\ntype: commitment\nstatus: open\ntitle: \"An older promise to publish the release notes\"\nwhat: \"Publish the release notes.\"\ndue: 2026-11-06\nowner: \"Kim Lee\"\nquotes:\n  - quote: \"I will publish the release notes, said the old plan\"\n    source: \"{OLDER}\"\n    tier: 2\n---\nPublish the release notes.\n"
    )
}

/// The promise thread, another channel's older promise, and `index.md` already linking the path
/// the other writer will create, so its write is no orphan.
fn older_world(label: &str) -> Result<World> {
    let mut world = World::new(label)?;
    promise_thread(&world)?;
    world.window(
        "20261029T120000Z-0000",
        &[(
            "slack",
            slack(
                OLDER,
                "2026-10-29T09:00:00Z",
                "Kim Lee",
                "U0KIM",
                "I will publish the release notes, said the old plan.",
            ),
        )],
    )?;
    world.link(COMMITMENT)?;
    world.start()?;
    Ok(world)
}

/// [`older_world`], with another thread creating the older commitment at the minted path
/// through the server while the model answers.
fn colliding_world(label: &str) -> Result<World> {
    let world = older_world(label)?;
    world
        .model
        .hook(Some(world.create_hook(COMMITMENT, &older_commitment())?))?;
    Ok(world)
}

/// [`older_world`], with the older commitment committed at the minted path straight to the
/// remote while the model answers: the server's `record show` does not see it, so the change
/// is sent, and the server's refused push and rebase answer a `409` on the path.
fn remote_colliding_world(label: &str) -> Result<World> {
    let world = older_world(label)?;
    world
        .model
        .hook(Some(world.remote_hook(COMMITMENT, &older_commitment())))?;
    Ok(world)
}

/// [`minted`] with another key, as a model that read the path-taken refusal answers.
fn renamed() -> Value {
    let mut renamed = minted();
    if let Some(new) = renamed
        .pointer_mut("/new_records/0")
        .and_then(Value::as_object_mut)
    {
        new.insert("key".to_owned(), json!("publish-the-release-notes"));
    }
    renamed
}

/// A new record's path that another thread creates while the model answers is read with
/// `record show` before the change is sent, and the answer is refused back to the model with
/// the reason, so it chooses another key; the second answer lands. The taken path is never
/// sent, so the server answers no `409`. Control: a build that sends the path gets a `409`,
/// builds the unit again, and its second request carries no reason.
///
/// A `409` on a record can still come when the path is created after that `record show` and
/// before the send; the fake model's hook runs while the model answers, before the `record
/// show`, so no test here reaches that window.
#[test]
fn a_new_path_another_thread_takes_during_the_call_is_refused_back_to_the_model() -> Result<()> {
    let mut world = colliding_world("extract-path-taken")?;
    world.model.answer(&minted())?;
    world.model.answer(&renamed())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    let requests = world.model.requests()?;
    let reason = requests
        .get(1)
        .and_then(|(_, body)| body.pointer("/messages/2/content/0"))
        .context("the second request sends the refusal back")?;
    assert_eq!(reason.get("is_error"), Some(&json!(true)), "{reason}");
    assert!(
        reason.to_string().contains(COMMITMENT) && reason.to_string().contains("already holds"),
        "{reason}"
    );
    assert_eq!(outcome(&output, PROMISE)?, "written");
    assert_eq!(world.read(COMMITMENT)?, older_commitment());
    let record = world.read("commitments/publish-the-release-notes.md")?;
    assert!(record.contains(PROMISE_QUOTE), "{record}");
    let log = world
        .server
        .as_mut()
        .context("the server is running")?
        .stop_and_read_stdout()?;
    assert!(
        !log.iter().any(|line| line.contains("\"status\":409")),
        "{log:?}"
    );
    Ok(())
}

/// A second answer that takes the same path is refused again, which holds the thread with no
/// write and no entry.
#[test]
fn a_new_path_still_taken_on_the_second_answer_holds_the_thread() -> Result<()> {
    let world = colliding_world("extract-path-taken-twice")?;
    world.model.answer(&minted())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "held");
    assert_eq!(world.entry(PROMISE)?, None);
    assert_eq!(world.read(COMMITMENT)?, older_commitment());
    assert!(!world.tree().join(PAGE).exists());
    Ok(())
}

/// A new record's path another writer commits straight to the remote, which the server's
/// `record show` does not see, is a `409` on that path when the change is sent: the unit is
/// built again, the model is called again, and its answer, naming the path again, is refused
/// back to it with the reason, so it chooses another key and the change lands, in three calls.
/// Control: a build that holds the thread on a `409` on a new record's path ends after one
/// call.
#[test]
fn a_409_on_a_new_records_path_builds_the_unit_again_and_the_model_chooses_another_key(
) -> Result<()> {
    let mut world = remote_colliding_world("extract-409-new-path")?;
    world.model.answer(&minted())?;
    world.model.answer(&minted())?;
    world.model.answer(&renamed())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 3, "{output:?}");
    let requests = world.model.requests()?;
    let reason = requests
        .get(2)
        .and_then(|(_, body)| body.pointer("/messages/2/content/0"))
        .context("the third request sends the refusal back")?;
    assert!(
        reason.to_string().contains(COMMITMENT) && reason.to_string().contains("already holds"),
        "{reason}"
    );
    assert_eq!(outcome(&output, PROMISE)?, "written");
    assert_eq!(world.read(COMMITMENT)?, older_commitment());
    let record = world.read("commitments/publish-the-release-notes.md")?;
    assert!(record.contains(PROMISE_QUOTE), "{record}");
    let log = world
        .server
        .as_mut()
        .context("the server is running")?
        .stop_and_read_stdout()?;
    assert!(
        log.iter().any(|line| line.contains("\"status\":409")),
        "{log:?}"
    );
    Ok(())
}

/// A thread whose answers keep failing holds after four calls, two builds of its unit with two
/// calls each: here the first answer misquotes its message, the second lands on the server as
/// a `409` on its new path, and both answers of the second build name that path again. Nothing
/// of the thread is written, no entry is made, and the other writer's record stands. Control: a
/// build that calls the model a third time in a build makes a fifth call.
#[test]
fn a_thread_holds_when_its_calls_run_out_after_four() -> Result<()> {
    let world = remote_colliding_world("extract-four-calls")?;
    let mut misquoted = minted();
    if let Some(quote) = misquoted.pointer_mut("/new_records/0/quotes/0/quote") {
        *quote = json!("I will publish the release notes tomorrow morning");
    }
    world.model.answer(&misquoted)?;
    world.model.answer(&minted())?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(world.model.calls()?, 4, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "held");
    let held = extract_lines(&output, PROMISE)
        .into_iter()
        .find(|line| line.starts_with(&format!("ctx extract: {PROMISE} held: ")))
        .context("a held line")?;
    assert!(held.contains("path-taken"), "{held}");
    assert_eq!(world.entry(PROMISE)?, None);
    assert_eq!(world.read(COMMITMENT)?, older_commitment());
    assert!(!world.tree().join(PAGE).exists());
    Ok(())
}

/// The most bytes `ctx serve` reads of a request's body: it sets no limit of its own, so the
/// change route's `Bytes` body takes axum's default (`DEFAULT_LIMIT` in axum-core 0.5.6).
const BODY_LIMIT: usize = 2_097_152;

/// A server error on the change's send holds that thread with its held line, which names the
/// cause, and the run goes on to its next key, which is written. Here the promise's commitment
/// renders a change over the server's body limit, so the server takes none of it. Which cause
/// is not asserted: the server may answer `413` or close the connection while the body is still
/// being sent, which the client sends again and then gives up on. Control: a build that ends
/// the run on the error prints no held line and never writes the next key.
#[test]
fn a_server_error_on_the_send_holds_that_thread_and_the_run_goes_on() -> Result<()> {
    let mut world = World::new("extract-send-error")?;
    question_thread(&world)?;
    world.window(
        "20261030T130000Z-0000",
        &[(
            "slack",
            slack(
                PROMISE,
                "2026-10-30T09:00:00Z",
                "Kim Lee",
                "U0KIM",
                "I will publish the release notes by November 6, once the build is green.",
            ),
        )],
    )?;
    world.start()?;
    let sentence = "Publish the release notes. ";
    let mut oversized = minted();
    if let Some(new) = oversized
        .pointer_mut("/new_records/0")
        .and_then(Value::as_object_mut)
    {
        new.insert(
            "item".to_owned(),
            json!(sentence.repeat(BODY_LIMIT / sentence.len() + 1)),
        );
    }
    world.model.answer(&oversized)?;
    world.model.answer(&answered())?;
    let output = world.extract(&["--session", "test-run", PROMISE, ROOT_Q])?;
    assert_eq!(output.exit_code, 1, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "held");
    let held = extract_lines(&output, PROMISE)
        .into_iter()
        .find_map(|line| {
            line.strip_prefix(&format!(
                "ctx extract: {PROMISE} held: sending the change to the server failed: "
            ))
        })
        .with_context(|| format!("no send held line: {output:?}"))?;
    assert!(
        ["refused (413)", "unavailable", "timeout"]
            .iter()
            .any(|cause| held.starts_with(cause)),
        "{held}"
    );
    assert_eq!(world.entry(PROMISE)?, None);
    assert!(!world.tree().join(COMMITMENT).exists());
    assert_eq!(outcome(&output, ROOT_Q)?, "written");
    assert!(
        world.read(QUESTION)?.contains("\nstatus: answered\n"),
        "{output:?}"
    );
    Ok(())
}

/// A Gmail thread whose messages span two months is linked from the page of its newest
/// message's month. Control: a build that pages by the oldest message writes
/// `indexes/gmail-2026-10.md` instead.
#[test]
fn a_gmail_thread_over_two_months_is_linked_from_its_newest_month() -> Result<()> {
    let mut world = World::new("extract-gmail-months")?;
    let thread = "gmail:thread/18f0000000000a00";
    let first = "gmail:18f0000000000a01";
    let second = "gmail:18f0000000000a02";
    let mail = |pointer: &str, ts: &str, author: &str, text: &str| {
        json!({
            "pointer": pointer, "thread": thread, "stream": "gmail", "ts": ts,
            "author": author, "text": text
        })
    };
    world.window(
        W1,
        &[(
            "gmail",
            mail(
                first,
                "2026-10-30T09:00:00Z",
                "Kim Lee <kim@example.com>",
                "Can you send the signed contract?",
            ),
        )],
    )?;
    world.window(
        "20261102T120000Z-0000",
        &[(
            "gmail",
            mail(
                second,
                "2026-11-02T09:00:00Z",
                "Ana Ortiz <ana@example.org>",
                "I will send the signed contract by November 9.",
            ),
        )],
    )?;
    world.start()?;
    world.model.answer(&json!({
        "records": [],
        "new_records": [{
            "key": "send-the-signed-contract", "type": "commitment",
            "title": "Ana Ortiz sends the signed contract",
            "item": "Send the signed contract.", "owner": "Ana Ortiz", "owner_note": null,
            "date": "2026-11-09", "waiting_on": [], "state": "open",
            "quotes": [{"pointer": second, "quote": "I will send the signed contract by November 9"}]
        }],
        "dispositions": [{"pointer": first, "reason": "nothing-new"}]
    }))?;
    let output = world.extract(&["--session", "test-run", thread])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(outcome(&output, thread)?, "written");
    let page = world.read("indexes/gmail-2026-11.md")?;
    assert!(
        page.ends_with(
            "\n- [[commitments/send-the-signed-contract]] — Ana Ortiz sends the signed contract\n"
        ),
        "{page}"
    );
    assert!(!world.tree().join("indexes/gmail-2026-10.md").exists());
    let index = world.read("index.md")?;
    assert!(index.ends_with("- [[indexes/gmail-2026-11]]\n"), "{index}");
    Ok(())
}

/// Extraction writes the outside sender's tier, not the list's configured domain. The relay is a
/// record a window stored from Gmail's REST API, whose raw message keeps the headers a relay is
/// read by.
#[test]
fn a_gmail_relay_writes_the_original_senders_tier() -> Result<()> {
    use base64::Engine as _;

    let mut world = World::new("extract-gmail-relay-tier")?;
    let pointer = "gmail:0000000000000001";
    let quote = "I will publish the release notes by November 6";
    let from = "'Outside' via List <announcements@example.com>";
    let record = json!({
        "pointer": pointer,
        "stream": "me",
        "ts": "2026-10-30T09:00:00Z",
        "label": "gmail",
        "author": from,
        "thread": "gmail:thread/cccccccccccccccc",
        "text": format!(
            "Message-Id: 0000000000000001\nThread-Id: cccccccccccccccc\nFrom: {from}\n\n{quote}"
        ),
        "aliases": ["0000000000000001", "cccccccccccccccc"],
        "raw": {
            "id": "0000000000000001",
            "threadId": "cccccccccccccccc",
            "internalDate": "1793350800000",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    {"name": "From", "value": from},
                    {"name": "List-Id", "value": "<announcements.example.com>"},
                    {"name": "X-Original-From", "value": "Outside <outside@partner.example>"}
                ],
                "body": {"data": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(quote)}
            }
        }
    });
    world.window(W1, &[("gmail", record)])?;
    world.start()?;
    world.model.answer(&json!({
        "records": [],
        "new_records": [{
            "key": "publish-release-notes", "type": "commitment",
            "title": "Publish the release notes",
            "item": "Publish the release notes.",
            "owner": "Outside", "owner_note": null, "date": "2026-11-06",
            "waiting_on": [], "state": "open",
            "quotes": [{"pointer": pointer, "quote": quote}]
        }],
        "dispositions": []
    }))?;

    let output = world.extract(&["--session", "test-run", pointer])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(outcome(&output, pointer)?, "written");
    let record = world.read(COMMITMENT)?;
    assert!(
        record.contains(&format!(
            "  - quote: \"{quote}\"\n    source: \"{pointer}\"\n    tier: 1\n"
        )),
        "{record}"
    );
    Ok(())
}

/// A verdict applied a second time, after the ledger entry was lost, puts nothing: the record
/// keeps the bytes the first write gave it, no commit is made, and the entry is `unchanged`.
#[test]
fn a_verdict_applied_twice_writes_nothing_the_second_time() -> Result<()> {
    let mut world = World::new("extract-twice")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let first = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(first.exit_code, 0, "{first:?}");
    let written = world.read(QUESTION)?;
    let head = world.head()?;
    world.forget_entry(ROOT_Q)?;

    let second = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(second.exit_code, 0, "{second:?}");
    assert_eq!(world.model.calls()?, 2, "{second:?}");
    assert_eq!(outcome(&second, ROOT_Q)?, "unchanged");
    assert_eq!(summary_field(&second, ROOT_Q, "puts")?, "0");
    assert_eq!(world.read(QUESTION)?, written);
    assert_eq!(world.head()?, head);
    let entry = world.entry(ROOT_Q)?.context("the thread has an entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("unchanged")), "{entry}");
    assert_eq!(entry.get("commit"), Some(&Value::Null), "{entry}");
    Ok(())
}

/// A review submitted with no text says what GitHub's page says it did, so an approval settles the
/// question that asked for it: the model reads those words, and its quote of them is written.
/// Control: a review that only comments, with no text, says nothing, so a quote of it is refused
/// and nothing is written.
#[test]
fn an_approval_with_no_text_settles_the_question_that_asked_for_it() -> Result<()> {
    const APPROVED: &str = "approved these changes";
    for (label, settles) in [("APPROVED", true), ("COMMENTED", false)] {
        let mut world = World::new("extract-approval-without-text")?;
        let message = |pointer: &str, ts: &str, author: &str, label: &str, text: &str| {
            json!({
                "pointer": pointer, "stream": "github:example-org/widgets", "ts": ts,
                "author": author, "label": label, "text": text, "raw": {"author_type": "User"}
            })
        };
        world.window(
            W1,
            &[
                (
                    "github",
                    message(
                        PULL,
                        "2026-10-30T09:00:00Z",
                        "kim-lee",
                        "pull",
                        "@ada, could you review this pull request before the release?",
                    ),
                ),
                (
                    "github",
                    message(REVIEW, "2026-10-30T10:00:00Z", "ada", label, ""),
                ),
            ],
        )?;
        world.record(REVIEW_QUESTION, REVIEW_TEXT)?;
        world.start()?;
        world.model.answer(&json!({
            "records": [{
                "id": "r1",
                "evidence": [{"pointer": REVIEW, "quote": APPROVED, "bears": "settles"}],
                "state": "answered", "state_pointer": REVIEW, "state_quote": APPROVED,
                "changes": [], "rows": []
            }],
            "new_records": [],
            "dispositions": [{"pointer": PULL, "reason": "already-recorded"}]
        }))?;
        let output = world.extract(&["--session", "test-run", PULL])?;
        let requests = world.model.requests()?;
        let (_, asked) = requests.first().context("the model was asked")?;
        assert_eq!(asked.to_string().contains(APPROVED), settles, "{asked}");
        assert_eq!(
            outcome(&output, PULL)?,
            if settles { "written" } else { "held" },
            "{output:?}"
        );
        let question = world.read(REVIEW_QUESTION)?;
        assert_eq!(question.contains("status: answered"), settles, "{question}");
        assert_eq!(question.contains(APPROVED), settles, "{question}");
    }
    Ok(())
}
