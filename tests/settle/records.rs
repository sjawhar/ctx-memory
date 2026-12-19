//! Commitments and questions: what a record is judged on, and when it closes.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{
    commitment, decision, fixture, meeting, meeting_store, question, ran, stored_saying, today,
    Extras, Proxy, ALL, SETTLE, TRACKER,
};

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
            .contains("settle: closed commitments/links-and-item.md: ACME-8 merged\n"),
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
            .contains("settle: closed commitments/via-comment.md: ACME-7 merged, ACME-8 merged\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A commitment whose item merged becomes `completed`, with the line that says which item and
/// when, and the item's web address as a tier 3 source. Control: a commitment whose item is open
/// is not touched.
#[test]
fn a_commitment_whose_item_merged_becomes_completed_with_its_line() -> Result<()> {
    let fixture = fixture(
        "settle-merged",
        Some(SETTLE),
        &[
            (
                "commitments/merged.md",
                commitment("Ada Lovelace", "ACME-1"),
            ),
            (
                "commitments/still-open.md",
                commitment("Ada Lovelace", "ACME-7"),
            ),
        ],
        &[("ACME-1", "merged"), ("ACME-7", "open")],
        &Extras::default(),
    )?;
    let open_before = fixture.text("commitments/still-open.md")?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("commitments/merged.md")?;
    let open_after = fixture.text("commitments/still-open.md")?;
    let line = format!("Closed by state: ACME-1 is merged (read {})", today());

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/merged.md: ACME-1 merged\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.trim_end().ends_with(&line), "{text}");
    assert_eq!(
        frontmatter
            .get("quotes")
            .and_then(Value::as_array)
            .and_then(|quotes| quotes.last()),
        Some(&json!({"quote": line, "source": format!("{TRACKER}ACME-1"), "tier": 3})),
        "{frontmatter}"
    );
    assert_eq!(
        frontmatter.get("quote"),
        Some(&json!("I will ship the widget.")),
        "the record's own quote stays: {frontmatter}"
    );
    assert_eq!(open_after, open_before);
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
/// the context source does not answer, is unreadable, though the answered ask lists the issue's
/// page, and the issue's own page would take an ask's page under it. Control: with the second ask
/// answered `open`, the question is left with no line.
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
    let before = unanswered.text("questions/two-asks.md")?;
    let run = unanswered.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(unanswered.text("questions/two-asks.md")?, before);
    assert!(
        run.stdout.contains(&format!(
            "settle: unreadable questions/two-asks.md: {TRACKER}ACME-4/asks/{second} came back \
             with no item\n"
        )),
        "{}",
        ran(&run)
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
    Ok(())
}

/// A question naming an issue that is done and an ask of it the context source does not answer
/// is unreadable: the ask's page is no page of the issue's. Control: once the ask is answered,
/// the question closes.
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
    let before = unanswered.text("questions/issue-and-ask.md")?;
    let run = unanswered.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(unanswered.text("questions/issue-and-ask.md")?, before);
    assert!(
        run.stdout.contains(&format!(
            "settle: unreadable questions/issue-and-ask.md: {TRACKER}ACME-5/asks/{ask} came back \
             with no item\n"
        )),
        "{}",
        ran(&run)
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

/// Subjects past one read's byte budget are left out by the server, which says how many, and a
/// record that lost any is unreadable: an item it names may be among them. Here 20 long addresses
/// pass the budget. Control: 18 of them fit, and the record closes.
#[test]
fn a_record_whose_subjects_pass_the_byte_budget_is_unreadable() -> Result<()> {
    let addresses = |count: usize| {
        (1..=count)
            .map(|n| format!("{TRACKER}ACME-{n}#{}", "x".repeat(400)))
            .collect::<Vec<_>>()
            .join(" and ")
    };
    let states: Vec<(String, &str)> = (1..=20).map(|n| (format!("ACME-{n}"), "merged")).collect();
    let states: Vec<(&str, &str)> = states
        .iter()
        .map(|(key, status)| (key.as_str(), *status))
        .collect();
    let fixture = fixture(
        "settle-byte-budget",
        Some(SETTLE),
        &[
            (
                "commitments/twenty.md",
                commitment("Ada Lovelace", &addresses(20)),
            ),
            (
                "commitments/eighteen.md",
                commitment("Ada Lovelace", &addresses(18)),
            ),
        ],
        &states,
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/twenty.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/twenty.md")?, before);
    assert!(
        run.stdout
            .contains("settle: unreadable commitments/twenty.md: the server left out "),
        "{}",
        ran(&run)
    );
    assert_eq!(
        fixture.status("commitments/eighteen.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    Ok(())
}

/// Without the meeting rule, the pass reads no meeting and changes none, whatever its date.
#[test]
fn a_meeting_is_not_touched_without_its_rule() -> Result<()> {
    let fixture = fixture(
        "settle-meeting-untouched",
        Some(SETTLE),
        &[(
            "meetings/past.md",
            meeting("open", Some("2026-11-18"), "echo:INVITE/1"),
        )],
        &[],
        &Extras {
            stored: meeting_store(),
            marker: true,
            ..Extras::default()
        },
    )?;
    let proxy = Proxy::plain(fixture.server.local_address()?)?;
    let before = fixture.text("meetings/past.md")?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let after = fixture.text("meetings/past.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    assert!(
        !proxy
            .commands()?
            .iter()
            .any(|argv| argv.iter().any(|word| word == "--kind")),
        "{:?}",
        proxy.commands()?
    );
    Ok(())
}

/// A record that names two items, one of them still open, stays open, and counts as left.
#[test]
fn a_record_with_one_item_still_open_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-two-items",
        Some(SETTLE),
        &[(
            "commitments/two.md",
            commitment("Ada Lovelace", "ACME-3 and ACME-4"),
        )],
        &[("ACME-3", "merged"), ("ACME-4", "open")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/two.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/two.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A record whose items all settle to one status closes, with one line for each item.
#[test]
fn a_record_whose_items_are_all_settled_closes_with_a_line_for_each() -> Result<()> {
    let fixture = fixture(
        "settle-both-items",
        Some(SETTLE),
        &[(
            "commitments/both.md",
            commitment("Ada Lovelace", "ACME-3 and ACME-4"),
        )],
        &[("ACME-3", "merged"), ("ACME-4", "done")],
        &Extras::default(),
    )?;
    let run = fixture.settle(&ALL)?;
    let (text, frontmatter) = fixture.show("commitments/both.md")?;
    let date = today();

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/both.md: ACME-3 merged, ACME-4 done\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(
        text.trim_end().ends_with(&format!(
            "Closed by state: ACME-3 is merged (read {date})\n\nClosed by state: ACME-4 is done (read {date})"
        )),
        "{text}"
    );
    Ok(())
}

/// Items that settle to different statuses: `closed` gives way to the other one, so a merged
/// change and the issue it closed make the commitment `completed`; any other mix closes nothing,
/// and the record is counted unreadable with a line naming each item and the status it maps to.
#[test]
fn closed_gives_way_to_another_status_and_any_other_mix_is_unreadable() -> Result<()> {
    let table = SETTLE.replace(
        "resolved = \"closed\" }\nquestion",
        "resolved = \"superseded\" }\nquestion",
    );
    let fixture = fixture(
        "settle-mixed",
        Some(&table),
        &[
            (
                "commitments/merged-and-closed.md",
                commitment("Ada Lovelace", "ACME-10 and ACME-11"),
            ),
            (
                "commitments/two-statuses.md",
                commitment("Ada Lovelace", "ACME-12 and ACME-13"),
            ),
        ],
        &[
            ("ACME-10", "merged"),
            ("ACME-11", "closed"),
            ("ACME-12", "merged"),
            ("ACME-13", "resolved"),
        ],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/two-statuses.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        fixture.status("commitments/merged-and-closed.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout.contains(
            "settle: closed commitments/merged-and-closed.md: ACME-10 merged, ACME-11 closed\n"
        ),
        "{}",
        ran(&run)
    );
    assert_eq!(fixture.text("commitments/two-statuses.md")?, before);
    assert!(
        run.stdout.contains(
            "settle: unreadable commitments/two-statuses.md: its items settle to more than one \
             status: ACME-12 merged (completed), ACME-13 resolved (superseded)\n"
        ),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An item's status is one of three things to the table: mapped for the record's type, which
/// closes the record; listed in `open`, which leaves it open, counted left with no line; or
/// neither, which leaves it open and counts it unreadable, with a line naming the item and its
/// status. Control: with no `open` list only `open` is open, so the same in-progress item is
/// unreadable.
#[test]
fn an_item_status_is_mapped_listed_open_or_unknown_to_the_table() -> Result<()> {
    let records = [
        (
            "commitments/in-progress.md",
            commitment("Ada Lovelace", "ACME-20"),
        ),
        (
            "commitments/canceled.md",
            commitment("Ada Lovelace", "ACME-21"),
        ),
        ("commitments/done.md", commitment("Ada Lovelace", "ACME-22")),
    ];
    let states = [
        ("ACME-20", "in_progress"),
        ("ACME-21", "canceled"),
        ("ACME-22", "done"),
    ];
    let listed = fixture(
        "settle-open-list",
        Some(&format!("{SETTLE}open = [\"open\", \"in_progress\"]\n")),
        &records,
        &states,
        &Extras::default(),
    )?;
    let in_progress = listed.text("commitments/in-progress.md")?;
    let canceled = listed.text("commitments/canceled.md")?;
    let run = listed.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(listed.text("commitments/in-progress.md")?, in_progress);
    assert!(!run.stdout.contains("in-progress.md"), "{}", ran(&run));
    assert_eq!(listed.text("commitments/canceled.md")?, canceled);
    assert!(
        run.stdout.contains(
            "settle: unreadable commitments/canceled.md: ACME-21 is canceled, which [settle] \
             maps to no status for a commitment and does not list as open\n"
        ),
        "{}",
        ran(&run)
    );
    assert_eq!(
        listed.status("commitments/done.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 1 unreadable\n"),
        "{}",
        ran(&run)
    );

    let unlisted = fixture(
        "settle-open-default",
        Some(SETTLE),
        &records[..1],
        &states[..1],
        &Extras::default(),
    )?;
    let run = unlisted.settle(&ALL)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout.contains(
            "settle: unreadable commitments/in-progress.md: ACME-20 is in_progress, which \
             [settle] maps to no status for a commitment and does not list as open\n"
        ),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A decision stays open: the table names no rule for its type.
#[test]
fn a_decision_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-decision",
        Some(SETTLE),
        &[("decisions/ship-first.md", decision("ACME-5"))],
        &[("ACME-5", "done")],
        &Extras::default(),
    )?;
    let before = fixture.text("decisions/ship-first.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("decisions/ship-first.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An item whose state the source does not know settles nothing, and the record is counted as
/// unreadable, with the item named.
#[test]
fn an_unknown_item_settles_nothing() -> Result<()> {
    let fixture = fixture(
        "settle-unknown",
        Some(SETTLE),
        &[(
            "commitments/unknown.md",
            commitment("Ada Lovelace", "ACME-6"),
        )],
        &[("ACME-6", "unknown")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/unknown.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/unknown.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .contains("settle: unreadable commitments/unknown.md: ACME-6 is unknown\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 0 left, 1 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// A record whose own text names no item is not touched.
#[test]
fn a_record_naming_no_item_is_not_touched() -> Result<()> {
    let fixture = fixture(
        "settle-no-item",
        Some(SETTLE),
        &[(
            "commitments/no-item.md",
            commitment("Ada Lovelace", "nothing"),
        )],
        &[],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/no-item.md")?;
    let run = fixture.settle(&ALL)?;
    let after = fixture.text("commitments/no-item.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(after, before);
    assert!(
        run.stdout
            .ends_with("settle: 0 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// An item that only a message of a thread the record cites names is no item of the record's:
/// the record whose own text names none stays open, while a control whose own text names the
/// same item closes.
#[test]
fn an_item_only_a_cited_thread_names_settles_nothing() -> Result<()> {
    let commitment_citing = |extra: &str| {
        format!(
            "---\ntype: commitment\nstatus: open\nowner: Ada Lovelace\nwhat: Write the design doc.\n\
             due: 2026-12-01\nquote: \"I will write the design doc.\"\n\
             source: \"the planning call, 2026-11-02\"\ntier: 3\n---\n\
             Agreed in echo:THREAD/1.{extra}\n"
        )
    };
    let fixture = fixture(
        "settle-thread-item",
        Some(SETTLE),
        &[
            ("commitments/design-doc.md", commitment_citing("")),
            (
                "commitments/design-doc-tracked.md",
                commitment_citing(" Tracked by ACME-1."),
            ),
        ],
        &[("ACME-1", "merged")],
        &Extras {
            stored: vec![stored_saying(
                "echo:THREAD/1",
                "C0EXAMPLE01",
                "Planning",
                "Unrelated: ACME-1 merged yesterday.",
            )],
            ..Extras::default()
        },
    )?;
    let before = fixture.text("commitments/design-doc.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/design-doc.md")?, before);
    assert_eq!(
        fixture.status("commitments/design-doc-tracked.md")?,
        "completed",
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

/// A subject the record names that comes back with no item, as a key the source cannot find,
/// leaves the record open and unreadable, with the subject named, though its other item settled.
#[test]
fn a_subject_with_no_item_leaves_the_record_unreadable() -> Result<()> {
    let fixture = fixture(
        "settle-partial",
        Some(SETTLE),
        &[(
            "commitments/partial.md",
            commitment("Ada Lovelace", "ACME-1 and ACME-2"),
        )],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/partial.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/partial.md")?, before);
    assert!(
        run.stdout
            .contains("settle: unreadable commitments/partial.md: ACME-2 came back with no item\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// The record's own source is its provenance, not what it tracks: a record whose only subject is
/// the web address in its `source` stays open, while a control that names the same address in
/// `tracked_by` closes.
#[test]
fn a_records_own_source_settles_nothing() -> Result<()> {
    let sourced = format!(
        "---\ntype: question\nstatus: open\nowner: Ada Lovelace\nquestion: Is the fix in?\n\
         quote: \"I'll fix this in a follow-up.\"\nsource: {TRACKER}ACME-3\ntier: 3\n---\n\
         Raised in review.\n"
    );
    let tracked = format!(
        "---\ntype: question\nstatus: open\nowner: Ada Lovelace\nquestion: Is the fix in?\n\
         tracked_by:\n  - {TRACKER}ACME-3\nquote: \"I'll fix this in a follow-up.\"\n\
         source: \"the review, 2026-11-02\"\ntier: 3\n---\nRaised in review.\n"
    );
    let fixture = fixture(
        "settle-own-source",
        Some(SETTLE),
        &[
            ("questions/sourced.md", sourced),
            ("questions/tracked.md", tracked),
        ],
        &[("ACME-3", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("questions/sourced.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("questions/sourced.md")?, before);
    assert_eq!(
        fixture.status("questions/tracked.md")?,
        "answered",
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

/// A record that names 30 subjects, as many as one context read sends, is unreadable: a read cut
/// at 30 could leave out one of its items. Control: one that names 29 closes.
#[test]
fn a_record_naming_30_subjects_is_unreadable() -> Result<()> {
    let keys = |count: usize| {
        (0..count)
            .map(|n| format!("ACME-{}", 200 + n))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let states: Vec<(String, &str)> = (0..30)
        .map(|n| (format!("ACME-{}", 200 + n), "merged"))
        .collect();
    let states: Vec<(&str, &str)> = states
        .iter()
        .map(|(key, status)| (key.as_str(), *status))
        .collect();
    let fixture = fixture(
        "settle-thirty",
        Some(SETTLE),
        &[
            (
                "commitments/thirty.md",
                commitment("Ada Lovelace", &keys(30)),
            ),
            (
                "commitments/twenty-nine.md",
                commitment("Ada Lovelace", &keys(29)),
            ),
        ],
        &states,
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/thirty.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/thirty.md")?, before);
    assert!(
        run.stdout.contains(
            "settle: unreadable commitments/thirty.md: its context names 30 subjects, as many as \
             one read sends, so an item of the record's may be left out\n"
        ),
        "{}",
        ran(&run)
    );
    assert_eq!(
        fixture.status("commitments/twenty-nine.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    Ok(())
}
