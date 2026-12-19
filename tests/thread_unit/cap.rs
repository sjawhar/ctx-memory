//! The cap of `ctx thread --unit` and the window a capped unit covers.

use anyhow::{Context as _, Result};
use ctx_memory::unit::estimated_tokens;
use serde_json::{json, Value};

use super::{array, long_thread, message, pointers, with, Fixture, ROOT};

/// A production unit over its cap keeps the first message, the newest, every new message, every
/// message a record cites and the newest others, and counts what it leaves out. With no ledger
/// entry the messages after the marker are the new ones. Control: a unit that dropped the new
/// reply, which is not the newest, fails.
#[test]
fn a_production_unit_over_its_cap_keeps_first_new_cited_and_newest() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    f.marker("20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(3)?, reply(7)?],
        "{unit}"
    );
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert_eq!(
        unit.get("omitted_from"),
        Some(&json!("2026-11-01T11:00:00Z"))
    );
    assert_eq!(unit.get("omitted_to"), Some(&json!("2026-11-01T16:00:00Z")));
    let new: Vec<bool> = array(&unit, "messages")?
        .iter()
        .map(|message| message.get("new") == Some(&json!(true)))
        .collect();
    assert_eq!(new, vec![false, false, true, false], "{unit}");
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000"))
    );
    Ok(())
}

/// A thread whose every message arrived in one window is trimmed like any other: a backfill
/// delivers a whole thread at once, and a replay of it must still fit the cap. Control: a cap
/// that kept every message of the thread's newest window keeps all eight and goes over.
#[test]
fn a_replay_of_a_one_window_thread_trims_it() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    f.marker("20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    // The cap never cuts the first or the newest message, and adds the others whole while they
    // fit, so a unit passes the cap by at most what those two take beyond it.
    let largest = array(&unit, "messages")?
        .iter()
        .map(|message| {
            serde_json::to_vec(message)
                .map(|json| json.len())
                .unwrap_or_default()
        })
        .max()
        .unwrap_or_default();
    let tokens = estimated_tokens(serde_json::to_vec(&unit)?.len());
    assert!(
        tokens <= 9_500 + estimated_tokens(largest),
        "{tokens} estimated tokens"
    );
    Ok(())
}

/// A capped unit never covers less than the thread's ledger entry already did: what an earlier
/// extraction read stays read. With the entry at the 3rd, a large reply of the 4th trimmed and
/// a reply of the 5th kept, the unit covers through the 3rd.
#[test]
fn a_capped_unit_covers_no_less_than_its_ledger_entry() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let large = "slack:C0EXAMPLE01/1793000120.000100";
    let small = "slack:C0EXAMPLE01/1793000121.000100";
    let reply = |pointer: &str, at: &str, text: &str| {
        (
            "slack",
            with(
                message(pointer, "C0EXAMPLE01", at, "bo", text),
                &json!({ "thread": ROOT }),
            ),
        )
    };
    f.window(
        "20261104T100000Z-0000",
        &[reply(large, "2026-11-01T20:00:00Z", &"word ".repeat(3700))],
    )?;
    f.window(
        "20261105T100000Z-0000",
        &[reply(small, "2026-11-01T21:00:00Z", "The last word.")],
    )?;
    f.ledger(ROOT, "20261103T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let kept = pointers(&unit)?;
    assert!(!kept.contains(&large.to_owned()), "{unit}");
    assert!(kept.contains(&small.to_owned()), "{unit}");
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A root and seven replies of about 2,000 estimated tokens each, all delivered in one window,
/// as a backfill or a mail thread fetched at once arrives.
fn one_window_thread(f: &Fixture) -> Result<()> {
    let body = "word ".repeat(920);
    let mut stored = vec![(
        "slack",
        message(ROOT, "C0EXAMPLE01", "2026-11-01T09:00:00Z", "ana", &body),
    )];
    for n in 1..=7 {
        stored.push((
            "slack",
            with(
                message(
                    &format!("slack:C0EXAMPLE01/17930001{n:02}.000100"),
                    "C0EXAMPLE01",
                    &format!("2026-11-01T1{n}:00:00Z"),
                    "bo",
                    &body,
                ),
                &json!({ "thread": ROOT }),
            ),
        ));
    }
    f.window("20261102T100000Z-0000", &stored)
}

/// In a named replay every message is new, and the cap still trims the oldest messages no
/// record cites. With no ledger entry the unit covers the newest window it kept before the
/// first message it trimmed, never the marker: the first trimmed message shares the root's
/// window, so that window. Control: a replay unit over its cap that trims nothing fails, and so
/// does one that floors at the marker, which gives 20261103.
#[test]
fn a_replay_unit_counts_every_message_new_and_still_trims_the_oldest() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    f.marker("20261103T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(6)?, reply(7)?],
        "{unit}"
    );
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert!(array(&unit, "messages")?
        .iter()
        .all(|message| message.get("new") == Some(&json!(true))));
    assert_eq!(unit.get("replay"), Some(&json!(true)));
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261102T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A replay that trims a message newer than the thread's ledger entry does not cover that
/// message's window: with the entry at the 2nd, the edited reply of the 3rd left out and a new
/// reply of the 4th kept, the unit covers through the 2nd only.
#[test]
fn a_replay_unit_covers_no_window_whose_new_message_it_trimmed() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    let eighth = "slack:C0EXAMPLE01/1793000108.000100";
    f.window(
        "20261104T100000Z-0000",
        &[(
            "slack",
            with(
                message(
                    eighth,
                    "C0EXAMPLE01",
                    "2026-11-01T18:00:00Z",
                    "bo",
                    &"word ".repeat(920),
                ),
                &json!({ "thread": ROOT }),
            ),
        )],
    )?;
    f.ledger(ROOT, "20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(7)?, eighth.to_owned()],
        "{unit}"
    );
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261102T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// The context source's answer for the thread is part of the unit and counts inside its cap: a
/// long answer leaves old uncited messages out, so the whole unit stays under `--max-tokens`.
/// Control: a unit that counted the context outside the cap would keep every message and go
/// over it.
#[test]
fn a_long_context_answer_counts_inside_the_cap() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    f.marker("20261103T100000Z-0000")?;
    f.context_source(100)?;
    let (unit, _) = f.unit(ROOT, &["--max-tokens", "31000"])?;
    assert!(
        unit.pointer("/context/items")
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() > 20),
        "{unit}"
    );
    assert_eq!(unit.get("context_withheld"), Some(&json!(false)));
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    let tokens = estimated_tokens(serde_json::to_vec(&unit)?.len());
    assert!(tokens <= 31_000, "{tokens} estimated tokens");
    Ok(())
}

/// A capped replay of a thread with no ledger entry covers only the windows before its first
/// trimmed message, whatever the marker says: the root in the 2nd, a large reply trimmed in the
/// 3rd and two replies kept in the 4th, with the marker on the 4th, cover through the 2nd.
/// Control: a unit that floors at the marker covers the 4th, past the trimmed reply.
#[test]
fn a_trimmed_replay_with_no_entry_covers_only_before_its_first_trimmed_message() -> Result<()> {
    let f = Fixture::new()?;
    let reply = |pointer: &str, at: &str, text: &str| {
        (
            "slack",
            with(
                message(pointer, "C0EXAMPLE01", at, "bo", text),
                &json!({ "thread": ROOT }),
            ),
        )
    };
    let large = "slack:C0EXAMPLE01/1793000101.000100";
    f.window(
        "20261102T100000Z-0000",
        &[(
            "slack",
            message(
                ROOT,
                "C0EXAMPLE01",
                "2026-11-01T09:00:00Z",
                "ana",
                "A start.",
            ),
        )],
    )?;
    f.window(
        "20261103T100000Z-0000",
        &[reply(large, "2026-11-01T10:00:00Z", &"word ".repeat(5000))],
    )?;
    f.window(
        "20261104T100000Z-0000",
        &[
            reply(
                "slack:C0EXAMPLE01/1793000102.000100",
                "2026-11-01T11:00:00Z",
                "A reply.",
            ),
            reply(
                "slack:C0EXAMPLE01/1793000103.000100",
                "2026-11-01T12:00:00Z",
                "The last reply.",
            ),
        ],
    )?;
    f.marker("20261104T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(!pointers(&unit)?.contains(&large.to_owned()), "{unit}");
    assert_eq!(unit.get("omitted"), Some(&json!(1)), "{unit}");
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261102T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A replay of a thread with no ledger entry whose messages are all in one window, trimmed,
/// covers the first message's window, which the trimmed messages share: never null, so its
/// stamp can name a window. Control: a unit that covers only the windows before the first
/// trimmed message answers `null`.
#[test]
fn a_trimmed_one_window_replay_with_no_entry_covers_the_first_messages_window() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261102T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A unit never covers past the newest window of its thread's stored messages, whatever its
/// ledger entry says, since the server refuses a stamp that does: with the entry at the 5th and
/// the thread's newest message in the 3rd, the unit covers the 3rd. Control: a unit that keeps
/// the entry's window answers the 5th.
#[test]
fn a_unit_never_covers_past_its_threads_newest_stored_window() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    f.ledger(ROOT, "20261105T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &[])?;
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}
