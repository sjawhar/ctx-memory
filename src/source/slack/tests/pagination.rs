//! Record preservation across paginated read-back and a held cursor.

use super::fixtures::*;
use super::replies::{slack_as_of, Generated};

const CHANNEL: &str = "C0EXAMPLE01";

fn paginated_fixture(
    c: DateTime<Utc>,
    a_reply: DateTime<Utc>,
    q_reply: DateTime<Utc>,
) -> Result<(Vec<Generated>, ThreadIndex)> {
    let e = c - Duration::hours(48);
    let q = c - Duration::days(10);
    let mut threads = vec![
        Generated {
            parent: c - Duration::days(5),
            replies: vec![a_reply],
        },
        Generated {
            parent: c - Duration::days(20),
            replies: vec![c - Duration::days(1)],
        },
        Generated {
            parent: q,
            replies: vec![q_reply],
        },
        Generated {
            parent: e + Duration::minutes(7),
            replies: Vec::new(),
        },
        Generated {
            parent: c + Duration::minutes(2),
            replies: Vec::new(),
        },
    ];
    // A ends E's first read-back page; the extra post above E shifts A and Q onto L's second.
    for second in 1..=998 {
        for parent in [e - Duration::seconds(second), q - Duration::seconds(second)] {
            threads.push(Generated {
                parent,
                replies: Vec::new(),
            });
        }
    }
    let mut index = ThreadIndex::new();
    for thread in &threads {
        if let Some(latest) = thread.replies.iter().copied().filter(|reply| *reply <= c).max() {
            update_thread_activity(
                &mut index,
                CHANNEL,
                &slack_ts(thread.parent),
                &slack_ts(latest),
            )?;
        }
    }
    Ok((threads, index))
}

fn fetch_at(
    root: &Path,
    threads: &[Generated],
    cursor: &mut String,
    end: DateTime<Utc>,
) -> Result<Vec<(String, bool)>> {
    let api = slack_as_of(threads, end, PageSize(999));
    let mut request = fetch_request(root, end, vec![CHANNEL.to_owned()], Vec::new());
    request.cursors.insert(CHANNEL.to_owned(), cursor.clone());
    let messages = fetch_messages(&request, &api)?;
    eprintln!(
        "fetch {cursor}..{end}: history_pages={}, history_calls={:?}, reply_calls={:?}",
        api.history_pages.get(),
        api.history_calls.borrow(),
        api.reply_calls.borrow(),
    );
    let ends: Vec<_> = messages
        .iter()
        .filter(|message| matches!(message, Message::StreamEnd { stream, .. } if stream == CHANNEL))
        .collect();
    let [Message::StreamEnd { status, error, .. }] = ends.as_slice() else {
        bail!("expected one stream end for {CHANNEL}: {messages:?}");
    };
    assert_eq!(*status, StreamStatus::Ok, "{messages:?}");
    assert!(error.is_none(), "{messages:?}");
    let next = stream_cursor(&messages, CHANNEL).context("the successful fetch returns a cursor")?;
    assert_eq!(next, end.to_rfc3339_opts(SecondsFormat::Secs, true));
    *cursor = next;
    Ok(records(&messages)
        .into_iter()
        .map(|record| (record.pointer.clone(), record.context))
        .collect())
}

fn record_at(timestamp: DateTime<Utc>, context: bool) -> (String, bool) {
    (format!("slack:{CHANNEL}/{}", slack_ts(timestamp)), context)
}

fn compare_hold(
    c: DateTime<Utc>,
    threads: &[Generated],
    index: &ThreadIndex,
    mut expected: Vec<(String, bool)>,
) -> Result<()> {
    let no_hold_root = scratch("paginated-no-hold")?;
    let held_root = scratch("paginated-held")?;
    write_index(&no_hold_root, index)?;
    write_index(&held_root, index)?;
    let mut no_hold_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut no_hold = fetch_at(
        &no_hold_root,
        threads,
        &mut no_hold_cursor,
        c + Duration::minutes(15),
    )?;
    no_hold.extend(fetch_at(
        &no_hold_root,
        threads,
        &mut no_hold_cursor,
        c + Duration::minutes(30),
    )?);
    let mut held_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut held = fetch_at(
        &held_root,
        threads,
        &mut held_cursor,
        c + Duration::days(4),
    )?;
    let post_hold = fetch_at(
        &held_root,
        threads,
        &mut held_cursor,
        c + Duration::days(4) + Duration::minutes(15),
    )?;
    std::fs::remove_dir_all(&no_hold_root)?;
    std::fs::remove_dir_all(&held_root)?;

    assert!(
        post_hold.is_empty(),
        "a fetch after the advanced held cursor emitted old records: {post_hold:?}"
    );
    held.extend(post_hold);
    no_hold.sort_unstable();
    held.sort_unstable();
    expected.sort_unstable();
    assert_eq!(no_hold, expected, "the no-hold baseline must be complete");
    assert_eq!(held, no_hold, "the hold lost records the no-hold chain stored");
    Ok(())
}

#[test]
fn a_paginated_cursor_read_preserves_the_window_end_records() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let q_reply = c + Duration::minutes(5);
    let (threads, index) = paginated_fixture(c, c - Duration::days(1), q_reply)?;
    let root = scratch("paginated-window-end")?;
    write_index(&root, &index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut actual = fetch_at(&root, &threads, &mut cursor, c + Duration::minutes(15))?;
    std::fs::remove_dir_all(&root)?;

    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(c - Duration::days(10), true),
        record_at(q_reply, false),
    ];
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn a_paginated_hold_reads_every_reply_the_no_hold_sequence_reads() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let q_reply = c + Duration::minutes(20);
    let (threads, index) = paginated_fixture(c, c - Duration::days(1), q_reply)?;
    compare_hold(
        c,
        &threads,
        &index,
        vec![
            record_at(c + Duration::minutes(2), false),
            record_at(c - Duration::days(10), true),
            record_at(q_reply, false),
        ],
    )
}

#[test]
fn a_paginated_hold_keeps_replies_discovered_after_its_index_grows() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let a_reply = c + Duration::minutes(10);
    let q_reply = c + Duration::minutes(20);
    let (threads, index) = paginated_fixture(c, a_reply, q_reply)?;
    compare_hold(
        c,
        &threads,
        &index,
        vec![
            record_at(c + Duration::minutes(2), false),
            record_at(c - Duration::days(5), true),
            record_at(a_reply, false),
            record_at(c - Duration::days(10), true),
            record_at(q_reply, false),
        ],
    )
}

fn rows_below_first_reply_horizon(
    c: DateTime<Utc>,
    normal: DateTime<Utc>,
    answered_rows: &[(i64, DateTime<Utc>)],
) -> Vec<Generated> {
    let e = c - Duration::hours(48);
    let mut threads = vec![Generated {
        parent: normal,
        replies: Vec::new(),
    }];
    for row in 1..=3_000 {
        threads.push(Generated {
            parent: e - Duration::seconds(row),
            replies: answered_rows
                .iter()
                .filter(|(answered_row, _)| *answered_row == row)
                .map(|(_, reply)| *reply)
                .collect(),
        });
    }
    threads
}

fn index_following(activity: &[(DateTime<Utc>, DateTime<Utc>)]) -> Result<ThreadIndex> {
    let mut index = ThreadIndex::new();
    for &(parent, latest) in activity {
        update_thread_activity(&mut index, CHANNEL, &slack_ts(parent), &slack_ts(latest))?;
    }
    Ok(index)
}

fn fetch_chain_at(
    c: DateTime<Utc>,
    threads: &[Generated],
    index: &ThreadIndex,
    ends: &[DateTime<Utc>],
) -> Result<Vec<(String, bool)>> {
    let root = scratch("pagination-inclusion-chain")?;
    write_index(&root, index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut found = Vec::new();
    for &end in ends {
        found.extend(fetch_at(&root, threads, &mut cursor, end)?);
    }
    std::fs::remove_dir_all(&root)?;
    Ok(found)
}

fn compare_hold_inclusion(
    c: DateTime<Utc>,
    threads: &[Generated],
    index: &ThreadIndex,
) -> Result<()> {
    let no_hold = fetch_chain_at(
        c,
        threads,
        index,
        &[c + Duration::minutes(15), c + Duration::minutes(30)],
    )?;
    let held = fetch_chain_at(
        c,
        threads,
        index,
        &[
            c + Duration::days(4),
            c + Duration::days(4) + Duration::minutes(15),
        ],
    )?;
    let normal = record_at(c + Duration::minutes(2), false);
    for (name, chain) in [("no-hold", &no_hold), ("held", &held)] {
        let mut counts = BTreeMap::new();
        for (pointer, context) in chain {
            if !context {
                *counts.entry(pointer.as_str()).or_insert(0_usize) += 1;
            }
        }
        for (pointer, count) in &counts {
            assert_eq!(*count, 1, "{name} repeats {pointer}");
        }
        assert_eq!(
            counts.get(normal.0.as_str()).copied(),
            Some(1),
            "{name} must store the ordinary message",
        );
    }
    // A parent can be an ordinary record in one chain and repeated context in the other.
    for (pointer, _) in &no_hold {
        assert!(
            held.iter().any(|(kept, _)| kept == pointer),
            "the hold loses {pointer}: no-hold={no_hold:?}, held={held:?}",
        );
    }
    Ok(())
}

/// Counting only unreached parents would give the second no-hold fetch more read-back
/// allowance than the held fetch, even though both initially follow the same parents.
#[test]
fn a_paginated_hold_keeps_records_when_a_followed_parent_moves_into_read_back() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let q_reply = c + Duration::minutes(20);
    let answered_rows = [(1_500, q_reply), (3_000, latest)];
    let normal = c + Duration::minutes(2);
    let mut threads = rows_below_first_reply_horizon(c, normal, &answered_rows);
    let parent = e + Duration::minutes(7);
    threads.push(Generated {
        parent,
        replies: vec![latest],
    });
    let oldest = e - Duration::seconds(3_000);
    let index = index_following(&[(parent, latest), (oldest, latest)])?;
    compare_hold_inclusion(c, &threads, &index)
}

/// A parent without new replies still enters the saved index and can enlarge a later
/// no-hold read-back; crediting only newly discovered active parents would miss it.
#[test]
fn a_paginated_hold_keeps_records_after_an_inactive_parent_enters_the_index() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let q_reply = c + Duration::minutes(20);
    let answered_rows = [(10, latest), (1_500, q_reply), (3_000, latest)];
    let normal = c + Duration::minutes(2);
    let threads = rows_below_first_reply_horizon(c, normal, &answered_rows);
    let oldest = e - Duration::seconds(3_000);
    let index = index_following(&[(oldest, latest)])?;
    compare_hold_inclusion(c, &threads, &index)
}

/// Without a cursor, reaching A leaves only B beyond the first page, so the existing
/// page-based bound leaves Q unread. A cursor-specific repair must preserve that choice.
#[test]
fn a_paginated_fetch_without_a_cursor_stops_before_the_unindexed_parent() -> Result<()> {
    let window_end = at("2026-10-01T00:00:00Z")?;
    let e = window_end - Duration::hours(48);
    let latest = window_end - Duration::days(1);
    let q_reply = window_end - Duration::minutes(5);
    let answered_rows = [(999, latest), (1_000, q_reply), (3_000, latest)];
    let normal = window_end - Duration::minutes(10);
    let threads = rows_below_first_reply_horizon(window_end, normal, &answered_rows);
    let first_page_parent = e - Duration::seconds(999);
    let oldest = e - Duration::seconds(3_000);
    let index = index_following(&[(first_page_parent, latest), (oldest, latest)])?;
    let root = scratch("pagination-no-cursor")?;
    write_index(&root, &index)?;
    let api = slack_as_of(&threads, window_end, PageSize(999));
    let request = fetch_request(&root, window_end, vec![CHANNEL.to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    let ends: Vec<_> = messages
        .iter()
        .filter(|message| matches!(message, Message::StreamEnd { stream, .. } if stream == CHANNEL))
        .collect();
    let [Message::StreamEnd { status, error, .. }] = ends.as_slice() else {
        bail!("expected one stream end for {CHANNEL}: {messages:?}");
    };
    assert_eq!(*status, StreamStatus::Ok, "{messages:?}");
    assert!(error.is_none(), "{messages:?}");
    assert_eq!(
        stream_cursor(&messages, CHANNEL),
        Some(window_end.to_rfc3339_opts(SecondsFormat::Secs, true)),
    );
    let actual: Vec<_> = records(&messages)
        .into_iter()
        .map(|record| (record.pointer.clone(), record.context))
        .collect();
    assert_eq!(actual, vec![record_at(normal, false)]);
    let calls = api.history_calls.borrow();
    let [mandatory, secondary] = calls.as_slice() else {
        bail!("expected one mandatory and one secondary history call: {calls:?}");
    };
    assert_eq!(mandatory, &(CHANNEL.to_owned(), e, window_end));
    assert_eq!(secondary.0, CHANNEL);
    assert!(secondary.2 < e, "the secondary read stays below E");
    assert_eq!(api.history_pages.get(), 2);
    Ok(())
}
