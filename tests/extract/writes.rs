//! What `ctx extract` writes: a new record linked from its container's index page, which a
//! first record creates and links from `index.md`; a `409` on linking pages alone applied again
//! with no new call; a `409` on a record that builds the unit again; and a verdict applied twice
//! that writes nothing the second time.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{
    answered, outcome, question_thread, slack, summary_field, World, QUESTION, ROOT_Q, W1,
};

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
/// the other thread will create, so its write is no orphan.
fn colliding_world(label: &str) -> Result<World> {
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
    world
        .model
        .hook(Some(world.create_hook(COMMITMENT, &older_commitment())?))?;
    Ok(world)
}

/// A `409` on a record, here the path a new record takes, which another thread created after
/// the unit was read, builds the unit again and calls once more; the second answer lands.
#[test]
fn a_409_on_a_record_builds_the_unit_again_and_calls_once_more() -> Result<()> {
    let world = colliding_world("extract-409-record")?;
    world.model.answer(&minted())?;
    let mut renamed = minted();
    if let Some(new) = renamed
        .pointer_mut("/new_records/0")
        .and_then(Value::as_object_mut)
    {
        new.insert("key".to_owned(), json!("publish-the-release-notes"));
    }
    world.model.answer(&renamed)?;
    let output = world.extract(&["--session", "test-run", PROMISE])?;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    assert_eq!(outcome(&output, PROMISE)?, "written");
    assert_eq!(world.read(COMMITMENT)?, older_commitment());
    let record = world.read("commitments/publish-the-release-notes.md")?;
    assert!(record.contains(PROMISE_QUOTE), "{record}");
    Ok(())
}

/// A second `409` on a record holds the thread with no write and no entry.
#[test]
fn a_second_409_on_a_record_holds_the_thread() -> Result<()> {
    let world = colliding_world("extract-409-twice")?;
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
