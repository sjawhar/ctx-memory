//! Which item answers a subject a record names: a link that is no item, a page under an item, an
//! ask's page, and a link an item only carries.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{commitment, fixture, question, ran, today, Extras, Model, ALL, SETTLE, TRACKER};

/// A link to a thing that has no state of its own, such as a file, a tree, a commit or an action
/// run, is no subject of a record when the table's `not_items` names its form: a record is judged
/// on its other subjects, and one with none left is left alone, with no line. Control: the same
/// record naming an item beside those links closes on that item.
#[test]
fn a_link_to_a_thing_that_is_not_an_item_is_no_subject() -> Result<()> {
    let links = format!(
        "{TRACKER}acme/widgets/blob/main/README.md, {TRACKER}acme/widgets/tree/main, \
         {TRACKER}acme/widgets/commit/0123abc and {TRACKER}acme/widgets/actions/runs/9"
    );
    let table =
        format!("{SETTLE}not_items = ['^{TRACKER}[^/]+/[^/]+/(blob|tree|commit|actions)/']\n");
    let fixture = fixture(
        "settle-not-items",
        Some(&table),
        &[
            (
                "commitments/only-links.md",
                commitment("Ada Lovelace", &links),
            ),
            (
                "commitments/links-and-item.md",
                commitment("Ada Lovelace", &format!("{links} and ACME-8")),
            ),
        ],
        &[("ACME-8", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/only-links.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/only-links.md")?, before);
    assert!(!run.stdout.contains("only-links.md"), "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/links-and-item.md: ACME-8 merged: The widget shipped with it.\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A page under an item, such as a comment, an artifact or a message on an issue, names that item,
/// as the context source answers it: a record that names an open item only through such a page
/// stays open, with no line, and closes once that item is settled too.
#[test]
fn a_page_under_an_item_is_that_item() -> Result<()> {
    let record = commitment(
        "Ada Lovelace",
        &format!("{TRACKER}ACME-7/comments/1, {TRACKER}ACME-7/messages/2 and ACME-8"),
    );
    let open = fixture(
        "settle-page-open",
        Some(SETTLE),
        &[("commitments/via-comment.md", record.clone())],
        &[("ACME-7", "open"), ("ACME-8", "merged")],
        &Extras::default(),
    )?;
    let before = open.text("commitments/via-comment.md")?;
    let run = open.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(open.text("commitments/via-comment.md")?, before);
    assert!(!run.stdout.contains("via-comment.md"), "{}", ran(&run));
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );

    let settled = fixture(
        "settle-page-settled",
        Some(SETTLE),
        &[("commitments/via-comment.md", record)],
        &[("ACME-7", "merged"), ("ACME-8", "merged")],
        &Extras::default(),
    )?;
    let run = settled.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/via-comment.md: ACME-7 merged, ACME-8 merged: The widget shipped with it.\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An ask is judged by its own state, never by its issue's, in both the forms a record names it:
/// its page, inside which the issue's key is no subject of its own, and its pointer. An answered
/// ask under an issue still in progress closes its question `answered`, with the ask's page as
/// the source; an open ask under an issue that is done keeps its question open, with no line.
#[test]
fn a_question_is_judged_by_its_asks_state_not_its_issues() -> Result<()> {
    let answered_ask = "11111111-2222-3333-4444-555555555555";
    let open_ask = "66666666-7777-8888-9999-000000000000";
    let fixture = fixture(
        "settle-asks",
        Some(SETTLE),
        &[
            (
                "questions/asked-by-page.md",
                question(
                    "Grace Hopper",
                    "Ada Lovelace",
                    &format!("{TRACKER}ACME-4/asks/{answered_ask}"),
                ),
            ),
            (
                "questions/asked-by-pointer.md",
                question(
                    "Grace Hopper",
                    "Ada Lovelace",
                    &format!("tracker://ACME-3/ask/{open_ask}"),
                ),
            ),
        ],
        &[
            ("ACME-4", "in_progress"),
            (&format!("tracker://ACME-4/ask/{answered_ask}"), "answered"),
            ("ACME-3", "done"),
            (&format!("tracker://ACME-3/ask/{open_ask}"), "open"),
        ],
        &Extras::default(),
    )?;
    let pointer_before = fixture.text("questions/asked-by-pointer.md")?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("questions/asked-by-page.md")?;
    let line = format!(
        "Closed by state: tracker://ACME-4/ask/{answered_ask} is answered (read {})",
        today()
    );

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        frontmatter.get("status"),
        Some(&json!("answered")),
        "{}",
        ran(&run)
    );
    assert!(text.trim_end().ends_with(&line), "{text}");
    let quotes = frontmatter
        .get("quotes")
        .and_then(Value::as_array)
        .context("the question has no quotes")?;
    assert_eq!(
        quotes.last(),
        Some(&json!({
            "quote": line,
            "source": format!("{TRACKER}ACME-4/asks/{answered_ask}"),
            "tier": 3,
        }))
    );
    assert_eq!(
        fixture.text("questions/asked-by-pointer.md")?,
        pointer_before
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A page under an issue is the issue's, though the issue's ask lists the issue's page among its
/// links too, as the production program gives an ask: only an item's own address, its first link,
/// answers a page under it. A question naming a comment on an issue still open and the issue's
/// answered ask stays open with no line. Control: once the issue is done, it closes.
#[test]
fn a_page_under_an_issue_is_the_issues_not_its_asks() -> Result<()> {
    let ask = "11111111-2222-3333-4444-555555555555";
    let record = question(
        "Grace Hopper",
        "Ada Lovelace",
        &format!("{TRACKER}ACME-7/comments/1 and {TRACKER}ACME-7/asks/{ask}"),
    );
    let pointer = format!("tracker://ACME-7/ask/{ask}");
    let open = fixture(
        "settle-comment-and-ask-open",
        Some(SETTLE),
        &[("questions/comment-and-ask.md", record.clone())],
        &[("ACME-7", "open"), (&pointer, "answered")],
        &Extras::default(),
    )?;
    let before = open.text("questions/comment-and-ask.md")?;
    let run = open.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(open.text("questions/comment-and-ask.md")?, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );

    let done = fixture(
        "settle-comment-and-ask-done",
        Some(SETTLE),
        &[("questions/comment-and-ask.md", record)],
        &[("ACME-7", "done"), (&pointer, "answered")],
        &Extras::default(),
    )?;
    let run = done.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        done.status("questions/comment-and-ask.md")?,
        "answered",
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An ask's page is that ask's or nothing's: a question naming two asks of one issue, one of which
/// the context source does not answer, goes to the model with that ask named as one with no known
/// state, though the answered ask lists the issue's page, and the issue's own page would take an
/// ask's page under it. Control: with the second ask answered `open`, the question is left with no
/// line and the model is not asked.
#[test]
fn an_ask_page_the_source_does_not_answer_is_no_other_items() -> Result<()> {
    let first = "11111111-2222-3333-4444-555555555555";
    let second = "66666666-7777-8888-9999-000000000000";
    let record = question(
        "Grace Hopper",
        "Ada Lovelace",
        &format!("{TRACKER}ACME-4/asks/{first} and {TRACKER}ACME-4/asks/{second}"),
    );
    let first_pointer = format!("tracker://ACME-4/ask/{first}");
    let second_pointer = format!("tracker://ACME-4/ask/{second}");
    let unanswered = fixture(
        "settle-two-asks-one-unanswered",
        Some(SETTLE),
        &[("questions/two-asks.md", record.clone())],
        &[(&first_pointer, "answered")],
        &Extras::default(),
    )?;
    unanswered.model.answer(
        200,
        Model::says(false, "The second ask has no known state."),
    )?;
    let run = unanswered.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(unanswered.status("questions/two-asks.md")?, "open");
    let asked = unanswered.model.asked()?.join("\n");
    assert!(
        asked.contains(&format!("- {first_pointer} is answered: "))
            && asked.contains(&format!("\n- {TRACKER}ACME-4/asks/{second}\n")),
        "{asked}"
    );

    let open = fixture(
        "settle-two-asks-one-open",
        Some(SETTLE),
        &[("questions/two-asks.md", record)],
        &[(&first_pointer, "answered"), (&second_pointer, "open")],
        &Extras::default(),
    )?;
    let run = open.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(open.model.asked()?, Vec::<String>::new());
    Ok(())
}

/// A question naming an issue that is done and an ask of it the context source does not answer
/// goes to the model with the ask named as one with no known state: the ask's page is no page of
/// the issue's. Control: once the ask is answered, no such name goes.
#[test]
fn an_ask_page_is_no_page_of_its_issue() -> Result<()> {
    let ask = "11111111-2222-3333-4444-555555555555";
    let record = question(
        "Grace Hopper",
        "Ada Lovelace",
        &format!("ACME-5 and {TRACKER}ACME-5/asks/{ask}"),
    );
    let pointer = format!("tracker://ACME-5/ask/{ask}");
    let unanswered = fixture(
        "settle-issue-and-unanswered-ask",
        Some(SETTLE),
        &[("questions/issue-and-ask.md", record.clone())],
        &[("ACME-5", "done")],
        &Extras::default(),
    )?;
    unanswered
        .model
        .answer(200, Model::says(false, "The ask has no known state."))?;
    let run = unanswered.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(unanswered.status("questions/issue-and-ask.md")?, "open");
    let asked = unanswered.model.asked()?.join("\n");
    assert!(
        asked.contains("Names in the record with no known state:")
            && asked.contains(&format!("\n- {TRACKER}ACME-5/asks/{ask}\n")),
        "{asked}"
    );

    let answered = fixture(
        "settle-issue-and-answered-ask",
        Some(SETTLE),
        &[("questions/issue-and-ask.md", record)],
        &[("ACME-5", "done"), (&pointer, "answered")],
        &Extras::default(),
    )?;
    let run = answered.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        answered.status("questions/issue-and-ask.md")?,
        "answered",
        "{}",
        ran(&run)
    );
    let asked = answered.model.asked()?.join("\n");
    assert!(!asked.contains("no known state:"), "{asked}");
    Ok(())
}

/// A pull request is judged by its own state, though the issue named beside it lists it among its
/// links, as an issue lists the pull requests that deliver it: a commitment naming an open pull
/// request and the issue it delivers, which is done, stays open with no line. Control: once the
/// pull request is merged, the commitment closes.
#[test]
fn a_link_an_item_carries_does_not_answer_for_its_own_item() -> Result<()> {
    let pull = format!("{TRACKER}code/widgets/pull/5");
    let record = commitment("Ada Lovelace", &format!("{pull}, which delivers ACME-9"));
    let carries = [("ACME-9", pull.as_str())];
    let open = fixture(
        "settle-carried-link-open",
        Some(SETTLE),
        &[("commitments/pr-and-issue.md", record.clone())],
        &[("code/widgets/pull/5", "open"), ("ACME-9", "done")],
        &Extras {
            carries: &carries,
            ..Extras::default()
        },
    )?;
    let before = open.text("commitments/pr-and-issue.md")?;
    let run = open.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(open.text("commitments/pr-and-issue.md")?, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );

    let merged = fixture(
        "settle-carried-link-merged",
        Some(SETTLE),
        &[("commitments/pr-and-issue.md", record)],
        &[("code/widgets/pull/5", "merged"), ("ACME-9", "done")],
        &Extras {
            carries: &carries,
            ..Extras::default()
        },
    )?;
    let run = merged.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        merged.status("commitments/pr-and-issue.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    Ok(())
}
