//! A hold whose catch-up straddles a slice boundary keeps every record the fetches without a
//! hold store, among them the late reply to Q, a message 48 hours and more before the cursor
//! that the index does not follow. These chains cross the held run's boundaries, so they are not
//! the aligned R1 comparison.

use super::fixtures::*;
use super::pagination::{assert_held_keeps, fetch_once, record_at, CHANNEL};
use super::replies::Generated;

fn history_before(c: DateTime<Utc>, reply: DateTime<Utc>) -> Vec<Generated> {
    let e = c - Duration::hours(48);
    let mut threads = vec![Generated {
        parent: c + Duration::minutes(2),
        replies: Vec::new(),
    }];
    for row in 1..=3_000 {
        threads.push(Generated {
            parent: e - Duration::seconds(row),
            replies: match row {
                1_500 => vec![reply],
                3_000 => vec![c - Duration::days(1)],
                _ => Vec::new(),
            },
        });
    }
    threads
}

/// Fetches each `(window end, cursor it moves to)` step from cursor C, and checks that the last
/// step stores nothing.
fn fetch_chain(
    c: DateTime<Utc>,
    threads: &[Generated],
    steps: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Result<Vec<(String, bool)>> {
    let root = scratch("slice-straddle")?;
    let mut index = ThreadIndex::new();
    update_thread_activity(
        &mut index,
        CHANNEL,
        &slack_ts(c - Duration::hours(48) - Duration::seconds(3_000)),
        &slack_ts(c - Duration::days(1)),
    )?;
    write_index(&root, &index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut found = Vec::new();
    for (step, &(window_end, moved_to)) in steps.iter().enumerate() {
        let records = fetch_once(&root, threads, None, &mut cursor, window_end, moved_to)?.records;
        if step + 1 == steps.len() {
            assert!(
                records.is_empty(),
                "the post-catch-up fetch replays records"
            );
        }
        found.extend(records);
    }
    std::fs::remove_dir_all(root)?;
    Ok(found)
}

/// Asserts that the no-hold chain stores exactly `expected`, and that the hold keeps it.
fn assert_preserved(
    c: DateTime<Utc>,
    mut expected: Vec<(String, bool)>,
    mut no_hold: Vec<(String, bool)>,
    held: &[(String, bool)],
) -> Result<()> {
    no_hold.sort_unstable();
    expected.sort_unstable();
    assert_eq!(no_hold, expected, "the no-hold baseline must be complete");
    assert_held_keeps(&no_hold, held, c, c + Duration::minutes(2))
}

#[test]
fn a_fetch_straddling_a_held_slice_keeps_the_late_reply_to_an_old_message() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let s = c + Duration::days(7);
    let window_end = c + Duration::days(10);
    let post = window_end + Duration::minutes(15);
    let q_reply = s - Duration::minutes(5);
    let z = s + Duration::minutes(1);
    let z_reply = s + Duration::minutes(3);
    let mut threads = history_before(c, q_reply);
    threads.push(Generated {
        parent: z,
        replies: vec![z_reply],
    });
    let mut no_hold_steps: Vec<_> = (1..=6)
        .map(|day| {
            let end = c + Duration::days(day);
            (end, end)
        })
        .collect();
    for end in [
        s - Duration::minutes(10),
        s + Duration::minutes(5),
        c + Duration::days(8),
        c + Duration::days(9),
        window_end,
        post,
    ] {
        no_hold_steps.push((end, end));
    }
    let no_hold = fetch_chain(c, &threads, &no_hold_steps)?;
    let held = fetch_chain(
        c,
        &threads,
        &[(window_end, s), (window_end, window_end), (post, post)],
    )?;
    // Every fetch reads the history back to its thread horizon, past Q, so the fetch whose
    // window holds Q's reply stores it, with Q as context.
    let expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(c - Duration::hours(48) - Duration::seconds(1_500), true),
        record_at(q_reply, false),
        record_at(z, false),
        record_at(z_reply, false),
    ];
    assert_preserved(c, expected, no_hold, &held)
}

#[test]
fn a_hold_keeps_the_late_reply_to_an_old_message_beside_a_recent_thread() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let window_end = c + Duration::days(4);
    let post = window_end + Duration::minutes(15);
    let y = c + Duration::days(3);
    let y_reply = y + Duration::hours(1);
    let q_reply = y + Duration::hours(18);
    let mut threads = history_before(c, q_reply);
    threads.push(Generated {
        parent: y,
        replies: vec![y_reply],
    });
    let no_hold_steps: Vec<_> = [
        c + Duration::days(1),
        c + Duration::days(2),
        y,
        y + Duration::hours(12),
        window_end,
        post,
    ]
    .into_iter()
    .map(|end| (end, end))
    .collect();
    let no_hold = fetch_chain(c, &threads, &no_hold_steps)?;
    let held = fetch_chain(c, &threads, &[(window_end, window_end), (post, post)])?;
    // Y is an ordinary record of the fetch to Y and context of the fetch that stores its reply;
    // Q is context of the fetch that stores its late reply.
    let expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(c - Duration::hours(48) - Duration::seconds(1_500), true),
        record_at(y, false),
        record_at(y, true),
        record_at(y_reply, false),
        record_at(q_reply, false),
    ];
    assert_preserved(c, expected, no_hold, &held)
}
