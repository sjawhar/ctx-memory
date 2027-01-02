//! A record whose items are settled is still left open when it says more than they do: a pass
//! closed it and someone reopened it, or it cites a message written after an item last changed.

use anyhow::Result;

use super::{commitment, fixture, ran, stored_at, Extras, ALL, SETTLE};

/// A commitment of Ada's that tracks `key` and cites `pointer`.
fn citing(key: &str, pointer: &str) -> String {
    commitment("Ada Lovelace", key).replace(
        "Tracked by",
        &format!("As {pointer} says, it is tracked by"),
    )
}

/// A record a pass closed and someone reopened, keeping the pass's `Closed by state:` line, stays
/// open on the next pass, with a line that says so, though its item is still settled. The line
/// comes from the pass's own writer: the first, hourly pass reads Ada's records alone. Control:
/// Grace's record, which no pass closed, closes on the second pass.
#[test]
fn a_record_reopened_after_a_pass_closed_it_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-reopened",
        Some(SETTLE),
        &[
            (
                "commitments/reopened.md",
                commitment("Ada Lovelace", "ACME-1"),
            ),
            (
                "commitments/never-closed.md",
                commitment("Grace Hopper", "ACME-2"),
            ),
        ],
        &[("ACME-1", "merged"), ("ACME-2", "merged")],
        &Extras::default(),
    )?;
    let first = fixture.settle(&["--hourly"])?;
    let closed = fixture.status("commitments/reopened.md")?;
    fixture.rewrite("commitments/reopened.md", |text| {
        format!(
            "{}\nReopened: the fix it merged is incomplete, and Ada still owes the rest.\n",
            text.replacen("status: completed", "status: open", 1)
        )
    })?;
    let reopened = fixture.text("commitments/reopened.md")?;
    let second = fixture.settle(&ALL)?;

    assert_eq!(first.exit_code, 0, "{}", ran(&first));
    assert_eq!(closed, "completed", "{}", ran(&first));
    assert_eq!(second.exit_code, 0, "{}", ran(&second));
    assert_eq!(fixture.text("commitments/reopened.md")?, reopened);
    assert!(
        second.stdout.contains(
            "settle: left commitments/reopened.md: it already holds a `Closed by state:` line \
             for ACME-1, so it was reopened after a pass closed it\n"
        ),
        "{}",
        ran(&second)
    );
    assert_eq!(
        fixture.status("commitments/never-closed.md")?,
        "completed",
        "{}",
        ran(&second)
    );
    assert!(
        second
            .stdout
            .ends_with("settle: 1 closed, 0 unconfirmed, 1 left, 0 unreadable\n"),
        "{}",
        ran(&second)
    );
    Ok(())
}

/// A record that holds the revisit judge's `Revisited and closed:` line was closed by that judge
/// and reopened since: the hourly pass leaves it open though its item is settled. Control: the
/// same commitment without the line closes.
#[test]
fn a_record_reopened_after_the_revisit_judge_closed_it_stays_open() -> Result<()> {
    let closed_line =
        "Revisited and closed: A newer change replaced it. (read 2026-12-05; cites ACME-1)";
    let fixture = fixture(
        "settle-revisit-reopened",
        Some(SETTLE),
        &[
            (
                "commitments/reopened.md",
                format!("{}\n{closed_line}\n", commitment("Ada Lovelace", "ACME-1")),
            ),
            (
                "commitments/never-closed.md",
                commitment("Ada Lovelace", "ACME-2"),
            ),
        ],
        &[("ACME-1", "merged"), ("ACME-2", "merged")],
        &Extras::default(),
    )?;
    let reopened = fixture.text("commitments/reopened.md")?;
    let run = fixture.settle(&["--hourly"])?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/reopened.md")?, reopened);
    assert!(
        run.stdout.contains(
            "settle: left commitments/reopened.md: it already holds a `Revisited and closed:` \
             line, so it was reopened after the revisit judge closed it\n"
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
    Ok(())
}

/// A commit that changes a record but leaves its status alone, as a bulk edit of every record's
/// tiers does, after its item last changed, does not stop the record closing: it cites no message
/// newer than the item.
#[test]
fn a_bulk_commit_that_leaves_status_alone_does_not_stop_a_close() -> Result<()> {
    let path = "commitments/bulk.md";
    let fixture = fixture(
        "settle-bulk",
        Some(SETTLE),
        &[(path, commitment("Ada Lovelace", "ACME-3"))],
        &[("ACME-3", "merged")],
        &Extras {
            updated: &[("ACME-3", "2026-01-01T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    fixture.rewrite(path, |text| text.replacen("tier: 3", "tier: 4", 1))?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "completed", "{}", ran(&run));
    Ok(())
}

/// A record written after its item closed, as the backfill writes them, that cites only messages
/// older than the item's last change closes.
#[test]
fn a_record_created_after_its_item_closed_citing_older_messages_closes() -> Result<()> {
    let path = "commitments/later.md";
    let fixture = fixture(
        "settle-created-after",
        Some(SETTLE),
        &[(path, citing("ACME-4", "echo:OLD/1"))],
        &[("ACME-4", "merged")],
        &Extras {
            stored: vec![stored_at(
                "echo:OLD/1",
                "C0EXAMPLE01",
                "Planning",
                "Ada will ship the widget.",
                "2026-11-18T18:30:00Z",
            )],
            updated: &[("ACME-4", "2026-11-20T00:00:00Z")],
            ..Extras::default()
        },
    )?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.status(path)?, "completed", "{}", ran(&run));
    Ok(())
}

/// A record that cites a message written after its item last changed stays open, with a line that
/// names the message and both times: the newer source wins over the item's older state, as the
/// ingest skill's rule says. Control: the record citing an older message, in the same pass, closes.
#[test]
fn a_record_citing_a_message_newer_than_its_item_stays_open() -> Result<()> {
    let fixture = fixture(
        "settle-cites-newer",
        Some(SETTLE),
        &[
            ("commitments/newer.md", citing("ACME-5", "echo:NEW/1")),
            ("commitments/older.md", citing("ACME-6", "echo:OLD/1")),
        ],
        &[("ACME-5", "merged"), ("ACME-6", "merged")],
        &Extras {
            stored: vec![
                stored_at(
                    "echo:NEW/1",
                    "C0EXAMPLE01",
                    "Planning",
                    "The widget is not done yet.",
                    "2026-11-18T18:30:00Z",
                ),
                stored_at(
                    "echo:OLD/1",
                    "C0EXAMPLE01",
                    "Planning",
                    "Ada will ship the widget.",
                    "2026-10-01T09:00:00Z",
                ),
            ],
            updated: &[
                ("ACME-5", "2026-11-01T00:00:00Z"),
                ("ACME-6", "2026-11-01T00:00:00Z"),
            ],
            ..Extras::default()
        },
    )?;
    let before = fixture.text("commitments/newer.md")?;
    let run = fixture.settle(&ALL)?;

    assert_eq!(run.exit_code, 0, "{}", ran(&run));
    assert_eq!(fixture.text("commitments/newer.md")?, before);
    assert!(
        run.stdout.contains(
            "settle: left commitments/newer.md: it cites echo:NEW/1, written at \
             2026-11-18T18:30:00Z, after 2026-11-01T00:00:00Z, the time ACME-5 is read as of\n"
        ),
        "{}",
        ran(&run)
    );
    assert_eq!(
        fixture.status("commitments/older.md")?,
        "completed",
        "{}",
        ran(&run)
    );
    Ok(())
}
