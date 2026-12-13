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
fn a_paginated_hold_preserves_discoveries_after_the_no_hold_index_grows() -> Result<()> {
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
