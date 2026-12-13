//! Reply preservation when a no-hold fetch crosses a catch-up boundary.

use std::collections::BTreeSet;

use super::fixtures::*;
use super::replies::{slack_as_of, Generated};

const CHANNEL: &str = "C0EXAMPLE01";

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
    for (step, &(window_end, expected_cursor)) in steps.iter().enumerate() {
        let api = slack_as_of(threads, window_end, PageSize(999));
        let mut request = fetch_request(&root, window_end, vec![CHANNEL.to_owned()], Vec::new());
        request.cursors.insert(CHANNEL.to_owned(), cursor.clone());
        let messages = fetch_messages(&request, &api)?;
        let ends: Vec<_> = messages
            .iter()
            .filter(|message| matches!(message, Message::StreamEnd { stream, .. } if stream == CHANNEL))
            .collect();
        let [Message::StreamEnd { status, error, .. }] = ends.as_slice() else {
            bail!("expected one stream end for {CHANNEL}: {messages:?}");
        };
        assert_eq!(*status, StreamStatus::Ok, "{messages:?}");
        assert!(error.is_none(), "{messages:?}");
        cursor = stream_cursor(&messages, CHANNEL).context("the fetch returns its actual cursor")?;
        assert_eq!(
            cursor,
            expected_cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
        );
        let records = records(&messages);
        if step + 1 == steps.len() {
            assert!(records.is_empty(), "the post-catch-up fetch replays records");
        }
        found.extend(
            records
                .into_iter()
                .map(|record| (record.pointer.clone(), record.context)),
        );
    }
    std::fs::remove_dir_all(root)?;
    Ok(found)
}

fn pointer(timestamp: DateTime<Utc>) -> String {
    format!("slack:{CHANNEL}/{}", slack_ts(timestamp))
}

fn assert_preserved(
    c: DateTime<Utc>,
    q_reply: DateTime<Utc>,
    required: &[DateTime<Utc>],
    no_hold: &[(String, bool)],
    held: &[(String, bool)],
) {
    let held_pointers: BTreeSet<_> = held.iter().map(|(p, _)| p).collect();
    for (name, records) in [("no-hold", no_hold), ("held", held)] {
        let mut messages = BTreeMap::new();
        for (pointer, context) in records {
            if !context {
                *messages.entry(pointer.as_str()).or_insert(0_usize) += 1;
            }
        }
        for (pointer, count) in &messages {
            assert_eq!(*count, 1, "{name} repeats {pointer}");
        }
        for &timestamp in required {
            assert_eq!(
                messages.get(pointer(timestamp).as_str()).copied(),
                Some(1),
                "{name} loses an ordinary message or its reply",
            );
        }
        if records.iter().any(|(p, _)| p == &pointer(q_reply)) {
            assert!(
                records.contains(&(
                    pointer(c - Duration::hours(48) - Duration::seconds(1_500)),
                    true,
                )),
                "{name} loses Q's parent context",
            );
        }
    }
    // A parent can be an ordinary record in one chain and repeated context in another.
    for (p, _) in no_hold {
        assert!(held_pointers.contains(p), "the hold loses {p}");
    }
}

#[test]
fn a_fetch_straddling_a_held_slice_cannot_fund_old_replies_with_a_future_parent() -> Result<()> {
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
    assert_preserved(
        c,
        q_reply,
        &[c + Duration::minutes(2), z, z_reply],
        &no_hold,
        &held,
    );
    Ok(())
}

#[test]
fn a_recent_parent_added_to_the_no_hold_index_cannot_fund_a_lost_old_reply() -> Result<()> {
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
    assert_preserved(
        c,
        q_reply,
        &[c + Duration::minutes(2), y, y_reply],
        &no_hold,
        &held,
    );
    Ok(())
}
