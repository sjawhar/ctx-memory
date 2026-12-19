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

/// The window a fixture delivers a thread in first, and the window after it.
const FIRST: &str = "20261102T100000Z-0000";
const SECOND: &str = "20261103T100000Z-0000";

/// A root and seven replies of about 2,000 estimated tokens each, as a backfill or a mail
/// thread fetched at once delivers them in one window.
fn one_window_records() -> Vec<(&'static str, Value)> {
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
    stored
}

/// The thread of [`one_window_records`], delivered in [`FIRST`].
fn one_window_thread(f: &Fixture) -> Result<()> {
    f.window(FIRST, &one_window_records())
}

/// In a named replay every message is new, and the cap still trims the oldest messages no
/// record cites. With no ledger entry the marker is the boundary: no message it trimmed is after
/// the marker, so the unit covers the newest window it kept, and never the marker itself, which
/// is no floor. Control: a replay unit over its cap that trims nothing fails, and so does one
/// that floors at the marker, which gives 20261103.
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

/// A replay of a thread whose every message was delivered again after its ledger entry, so all
/// are new by the entry, covers only the entry when the cap trims some of them: eight messages
/// of about 2,000 tokens delivered in the 2nd and again in the 3rd, the entry at the 2nd and a
/// cap of 9,500 omit 4 and cover the 2nd. Control: a unit that falls back to the trimmed
/// messages' own window covers the 3rd, and with it the 4 messages no model saw.
#[test]
fn a_replay_delivered_again_after_its_entry_covers_only_the_entry() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    f.window(SECOND, &one_window_records())?;
    f.ledger(ROOT, FIRST)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert_eq!(unit.get("covered_through"), Some(&json!(FIRST)), "{unit}");
    Ok(())
}

/// A replay of a thread with no ledger entry, every message in one window after the marker, so
/// all are new by the marker, covers only the marker's window when the cap trims some: the
/// thread in the 3rd and the marker on the 2nd omit 4 and cover the 2nd. Control: a unit that
/// falls back to the trimmed messages' own window covers the 3rd.
#[test]
fn a_trimmed_one_window_replay_covers_the_marker_before_it() -> Result<()> {
    let f = Fixture::new()?;
    f.window(FIRST, &[])?;
    f.window(SECOND, &one_window_records())?;
    f.marker(FIRST)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert_eq!(unit.get("covered_through"), Some(&json!(FIRST)), "{unit}");
    Ok(())
}

/// With no ledger entry and no marker there is no boundary, so a replay that trims messages of
/// a one-window thread covers no window at all: `covered_through` is `null`, and what is done
/// with that is the extraction's. Control: a unit that falls back to the trimmed messages' own
/// window answers the 2nd, covering the messages it left out.
#[test]
fn a_trimmed_replay_with_no_entry_and_no_marker_covers_nothing() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    assert_eq!(unit.get("covered_through"), Some(&Value::Null), "{unit}");
    Ok(())
}

/// With no entry and no marker there is no boundary, but a unit that kept a window earlier than
/// the first message it left out still covers it: the root in the 1st and seven replies in the
/// 2nd, a cap of 9,500 keeps the root and replies 5 to 7, leaves out replies 1 to 4, and covers
/// the 1st, the root's window, which holds none of them. `null` is only for a unit that kept no
/// earlier window. Control: a unit that falls back to the missing boundary whenever it leaves a
/// message out answers `null`.
#[test]
fn a_trimmed_replay_with_no_boundary_covers_its_earlier_kept_window() -> Result<()> {
    let f = Fixture::new()?;
    let root = "20261101T100000Z-0000";
    let mut records = one_window_records();
    let replies = records.split_off(1);
    f.window(root, &records)?;
    f.window(FIRST, &replies)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| format!("slack:C0EXAMPLE01/17930001{n:02}.000100");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(5), reply(6), reply(7)],
        "{unit}"
    );
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert_eq!(unit.get("covered_through"), Some(&json!(root)), "{unit}");
    Ok(())
}

/// Old messages the cap trims at or before the boundary hold no coverage back: with the old
/// messages in the 2nd, the marker on the 2nd, one new reply in the 3rd and no entry, a
/// production read omits old messages and covers the 3rd, and so does a replay, whose trimmed
/// messages are not after the marker. Control: a unit that holds coverage back for every
/// trimmed message gives the 2nd for the replay.
#[test]
fn old_messages_trimmed_before_the_marker_hold_no_coverage_back() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    f.window(
        SECOND,
        &[(
            "slack",
            with(
                message(
                    "slack:C0EXAMPLE01/1793000120.000100",
                    "C0EXAMPLE01",
                    "2026-11-01T20:00:00Z",
                    "bo",
                    "A new reply.",
                ),
                &json!({ "thread": ROOT }),
            ),
        )],
    )?;
    f.marker(FIRST)?;
    for flags in [
        &["--max-tokens", "9500"][..],
        &["--replay", "--max-tokens", "9500"],
    ] {
        let (unit, _) = f.unit(ROOT, flags)?;
        assert!(
            unit.get("omitted")
                .and_then(Value::as_u64)
                .is_some_and(|omitted| omitted > 0),
            "{flags:?}: {unit}"
        );
        assert_eq!(
            unit.get("covered_through"),
            Some(&json!(SECOND)),
            "{flags:?}: {unit}"
        );
    }
    Ok(())
}

/// A replay whose first message was edited into a later window than the replies it trims never
/// covers those replies: with no entry, the marker at the 1st, the root posted in the 2nd and
/// edited into the 3rd, and seven replies in the 2nd, a cap of 9,500 keeps the root and replies 5
/// to 7, leaves out replies 1 to 4, and covers the 1st, the marker. Controls: a unit that falls
/// back to the first message's window covers the 3rd, and one that falls back to the first
/// omitted message's window covers the 2nd; both cover replies 1 to 4.
#[test]
fn a_replay_with_an_edited_root_never_covers_the_replies_it_trimmed() -> Result<()> {
    let f = Fixture::new()?;
    let marker = "20261101T100000Z-0000";
    f.window(marker, &[])?;
    one_window_thread(&f)?;
    f.window(
        SECOND,
        &[(
            "slack",
            message(
                ROOT,
                "C0EXAMPLE01",
                "2026-11-01T09:00:00Z",
                "ana",
                &format!("{}edited", "word ".repeat(920)),
            ),
        )],
    )?;
    f.marker(marker)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| format!("slack:C0EXAMPLE01/17930001{n:02}.000100");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(5), reply(6), reply(7)],
        "{unit}"
    );
    assert_eq!(unit.get("covered_through"), Some(&json!(marker)), "{unit}");
    Ok(())
}

/// A capped replay of a thread with no ledger entry covers only the windows before its first
/// message left out after the marker, and the marker is no floor: the root in the 2nd, the marker
/// on the 3rd, a large reply trimmed in the 4th and two replies kept in the 5th cover through the
/// 2nd. Control: a unit that floors at the marker covers the 3rd.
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
        FIRST,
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
    f.window(SECOND, &[])?;
    f.window(
        "20261104T100000Z-0000",
        &[reply(large, "2026-11-01T10:00:00Z", &"word ".repeat(5000))],
    )?;
    f.window(
        "20261105T100000Z-0000",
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
    f.marker(SECOND)?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(!pointers(&unit)?.contains(&large.to_owned()), "{unit}");
    assert_eq!(unit.get("omitted"), Some(&json!(1)), "{unit}");
    assert_eq!(unit.get("covered_through"), Some(&json!(FIRST)), "{unit}");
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
