//! Commitments and questions: what a record is judged on, and when it closes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use super::{
    another_writer, commitment, decision, fixture, meeting, meeting_store, question, ran,
    stored_saying, today, Before, Extras, Proxy, ALL, SETTLE, TRACKER,
};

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

/// A record whose body already holds a `Closed by state:` line for its item was closed by a pass
/// and reopened since, by a person or the ingest: it stays open, with a line that says so, though
/// its item is still settled. Control: a record never closed closes.
#[test]
fn a_record_reopened_after_a_pass_closed_it_stays_open() -> Result<()> {
    let reopened = commitment("Ada Lovelace", "ACME-1")
        + "\nClosed by state: ACME-1 is merged (read 2026-12-18)\n\nReopened: the fix it merged \
           is incomplete, and Ada still owes the rest.\n";
    let fixture = fixture(
        "settle-reopened",
        Some(SETTLE),
        &[
            ("commitments/reopened.md", reopened),
            (
                "commitments/never-closed.md",
                commitment("Ada Lovelace", "ACME-2"),
            ),
        ],
        &[("ACME-1", "merged"), ("ACME-2", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/reopened.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/reopened.md")?, before);
    assert!(
        run.stdout.contains(
            "settle: left commitments/reopened.md: it already holds a `Closed by state:` line \
             for ACME-1, so it was reopened after a pass closed it\n"
        ),
        "{}",
        ran(&run)
    );
    assert_eq!(
        fixture.status("commitments/never-closed.md")?,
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

/// A record that changed after its item last did stays open, with a line that says when each
/// changed: whoever changed it saw the item's state and kept it open, as the ingest keeps a record
/// whose cited source is newer than its context. Control: a record last changed before its item
/// closes.
#[test]
fn a_record_that_changed_after_its_item_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-changed-after",
        Some(SETTLE),
        &[
            (
                "commitments/changed.md",
                commitment("Ada Lovelace", "ACME-3"),
            ),
            (
                "commitments/unchanged.md",
                commitment("Ada Lovelace", "ACME-4"),
            ),
        ],
        &[("ACME-3", "merged"), ("ACME-4", "merged")],
        &Extras {
            updated: &[("ACME-3", "2026-01-01T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    let before = fixture.text("commitments/changed.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/changed.md")?, before);
    assert!(
        run.stdout
            .contains("settle: left commitments/changed.md: it changed at "),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .contains(", after ACME-3 last changed at 2026-01-01T00:00:00Z\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(
        fixture.status("commitments/unchanged.md")?,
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

/// A record another writer changes between the pass's read and its write is refused as
/// `stale_record`; the pass reads it again once and writes it then, keeping the other writer's
/// change.
#[test]
fn a_stale_record_is_read_again_once() -> Result<()> {
    let path = "commitments/raced.md";
    let fixture = fixture(
        "settle-stale",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let target = fixture.server.local_address()?;
    let raced = Arc::new(Mutex::new(false));
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .no_proxy()
        .build()?;
    let before: Before = Box::new(move |request| {
        if request.path != "/v1/records/put" {
            return Ok(());
        }
        let mut once = raced.lock().map_err(|_| anyhow!("poisoned"))?;
        if *once {
            return Ok(());
        }
        *once = true;
        another_writer(&http, target, path, "Another writer's line.")
    });
    let proxy = Proxy::start(target, before, Box::new(|_, answer| Ok(answer)))?;
    let run = fixture.settle_through(&proxy.origin, &ALL)?;
    let (text, frontmatter) = fixture.show(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(proxy.puts_of(path)?, 2, "{}", ran(&run));
    assert_eq!(frontmatter.get("status"), Some(&json!("completed")));
    assert!(text.contains("Another writer's line."), "{text}");
    assert!(
        run.stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&run)
    );
    Ok(())
}

/// `--dry-run` says what the pass would do and writes nothing.
#[test]
fn a_dry_run_writes_nothing() -> Result<()> {
    let fixture = fixture(
        "settle-dry-run",
        Some(SETTLE),
        &[(
            "commitments/merged.md",
            commitment("Ada Lovelace", "ACME-1"),
        )],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = fixture.text("commitments/merged.md")?;
    let main_before = fixture.main()?;
    let run = fixture.settle(&["--daily", "--slice", "all", "--dry-run"])?;
    let after = fixture.text("commitments/merged.md")?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert!(
        run.stdout
            .contains("settle: closed commitments/merged.md: ACME-1 merged\n"),
        "{}",
        ran(&run)
    );
    assert!(
        run.stdout
            .contains("settle: dry run; nothing was written\n"),
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    assert_eq!(fixture.main()?, main_before);
    Ok(())
}

/// The slice of `path`: the first byte of its SHA-256, modulo 24.
fn slice_of(path: &str) -> u8 {
    sha2::Sha256::digest(path.as_bytes())
        .first()
        .map_or(0, |byte| byte % 24)
}

/// The 24 daily slices cover each open record exactly once: the record whose path's SHA-256
/// starts with a byte that is the slice, modulo 24.
#[test]
fn the_24_slices_cover_each_path_exactly_once() -> Result<()> {
    let paths: Vec<String> = (1..=30)
        .map(|n| format!("commitments/widget-{n:02}.md"))
        .collect();
    let keys: Vec<String> = (0..paths.len())
        .map(|n| format!("ACME-{}", n + 100))
        .collect();
    let records: Vec<(&str, String)> = paths
        .iter()
        .zip(&keys)
        .map(|(path, key)| (path.as_str(), commitment("Ada Lovelace", key)))
        .collect();
    let states: Vec<(&str, &str)> = keys.iter().map(|key| (key.as_str(), "merged")).collect();
    let fixture = fixture(
        "settle-slices",
        Some(SETTLE),
        &records,
        &states,
        &Extras::default(),
    )?;
    let mut seen: Vec<(String, u8)> = Vec::new();
    for slice in 0..24_u8 {
        let run = fixture.settle(&["--daily", "--slice", &slice.to_string(), "--dry-run"])?;
        anyhow::ensure!(run.exit_code == 0, "{}", ran(&run));
        for line in run.stdout.lines() {
            if let Some(rest) = line.strip_prefix("settle: closed ") {
                let (path, _) = rest
                    .split_once(": ")
                    .context("a closed line names a path")?;
                seen.push((path.to_owned(), slice));
            }
        }
    }
    seen.sort();
    let mut expected: Vec<(String, u8)> = paths
        .iter()
        .map(|path| (path.clone(), slice_of(path)))
        .collect();
    expected.sort();

    assert_eq!(seen, expected);
    Ok(())
}

/// A server whose rules answer has no `settle`, as one older than the pass answers, makes the
/// pass a no-op that says so and exits 0; so does a tree with no `[settle]` table.
#[test]
fn an_older_servers_rules_answer_makes_it_a_no_op() -> Result<()> {
    let path = "commitments/merged.md";
    let tabled = fixture(
        "settle-older-server",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let older = Proxy::start(
        tabled.server.local_address()?,
        Box::new(|_| Ok(())),
        Box::new(|request, answer| {
            if request.path != "/v1/command"
                || !super::argv_of(request)?.iter().any(|word| word == "rules")
            {
                return Ok(answer);
            }
            without_settle(answer)
        }),
    )?;
    let before = tabled.text(path)?;
    let run = tabled.settle_through(&older.origin, &ALL)?;
    let after = tabled.text(path)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);

    let untabled = fixture(
        "settle-no-table",
        None,
        &[(path, commitment("Ada Lovelace", "ACME-1"))],
        &[("ACME-1", "merged")],
        &Extras::default(),
    )?;
    let before = untabled.text(path)?;
    let run = untabled.settle(&ALL)?;
    let after = untabled.text(path)?;
    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(
        run.stdout,
        "settle: the server names no [settle] table; nothing to do\n",
        "{}",
        ran(&run)
    );
    assert_eq!(after, before);
    Ok(())
}

/// The answer to a forwarded `rules` with no `settle` in its data, as an older server gives it.
fn without_settle(answer: super::Response) -> Result<super::Response> {
    let mut captured: Value = serde_json::from_slice(&answer.body)?;
    let stdout = captured
        .get("stdout")
        .and_then(Value::as_str)
        .context("the rules answer printed nothing")?;
    let mut envelope: Value = serde_json::from_str(stdout)?;
    if let Some(data) = envelope.get_mut("data").and_then(Value::as_object_mut) {
        data.remove("settle");
        data.remove("settle_error");
    }
    if let Some(object) = captured.as_object_mut() {
        object.insert("stdout".to_owned(), json!(format!("{envelope}\n")));
    }
    Ok(super::Response {
        body: captured.to_string().into_bytes(),
        ..answer
    })
}

/// `--hourly` takes the open records a person the table names owns or waits on, and no other.
#[test]
fn the_hourly_pass_takes_the_records_of_the_tables_people() -> Result<()> {
    let fixture = fixture(
        "settle-hourly",
        Some(SETTLE),
        &[
            ("commitments/ada.md", commitment("Ada Lovelace", "ACME-1")),
            (
                "questions/waits-on-ada.md",
                question("Grace Hopper", "Ada Lovelace", "ACME-2"),
            ),
            ("commitments/grace.md", commitment("Grace Hopper", "ACME-8")),
        ],
        &[
            ("ACME-1", "merged"),
            ("ACME-2", "answered"),
            ("ACME-8", "merged"),
        ],
        &Extras::default(),
    )?;
    let hourly = fixture.settle(&["--hourly"])?;
    let ada = fixture.status("commitments/ada.md")?;
    let waits = fixture.status("questions/waits-on-ada.md")?;
    let grace_after_hourly = fixture.status("commitments/grace.md")?;
    let daily = fixture.settle(&ALL)?;
    let grace_after_daily = fixture.status("commitments/grace.md")?;

    assert_eq!(hourly.exit_code, 0, "{}", ran(&hourly));
    assert_eq!(ada, "completed");
    assert_eq!(waits, "answered");
    assert_eq!(grace_after_hourly, "open", "{}", ran(&hourly));
    assert!(
        hourly
            .stdout
            .ends_with("settle: 2 closed, 0 unconfirmed, 0 left, 0 unreadable\n"),
        "{}",
        ran(&hourly)
    );
    assert_eq!(daily.exit_code, 0, "{}", ran(&daily));
    assert_eq!(grace_after_daily, "completed");
    Ok(())
}
