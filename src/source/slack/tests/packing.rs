//! Record preservation across request-dependent history pages.

use super::fixtures::*;
use super::replies::{slack_as_of, Generated};

const CHANNEL: &str = "C0EXAMPLE01";

fn short_page_fixture(
    c: DateTime<Utc>,
    q_reply: DateTime<Utc>,
) -> Result<(Vec<Generated>, ThreadIndex)> {
    let e = c - Duration::hours(48);
    let mut threads = vec![Generated {
        parent: c + Duration::minutes(2),
        replies: Vec::new(),
    }];
    for row in 1..=1_500 {
        threads.push(Generated {
            parent: e - Duration::seconds(row),
            replies: match row {
                500 => vec![q_reply],
                1_500 => vec![c - Duration::days(1)],
                _ => Vec::new(),
            },
        });
    }
    let mut index = ThreadIndex::new();
    update_thread_activity(
        &mut index,
        CHANNEL,
        &slack_ts(e - Duration::seconds(1_500)),
        &slack_ts(c - Duration::days(1)),
    )?;
    Ok((threads, index))
}

fn fetch_at(
    root: &Path,
    threads: &[Generated],
    page_by_latest: Option<(DateTime<Utc>, &[PageSize])>,
    cursor: &mut String,
    end: DateTime<Utc>,
) -> Result<Vec<(String, bool)>> {
    let mut api = slack_as_of(threads, end, PageSize(999));
    if let Some((latest, sizes)) = page_by_latest {
        api.history_page_by_latest.insert(latest, sizes.to_vec());
    }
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

#[test]
fn a_request_dependent_page_fill_preserves_the_window_end_records() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let q_reply = c + Duration::minutes(5);
    let (threads, index) = short_page_fixture(c, q_reply)?;
    let root = scratch("packing-window-end")?;
    write_index(&root, &index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut actual = fetch_at(
        &root,
        &threads,
        Some((e - Duration::microseconds(1), &[PageSize(10)])),
        &mut cursor,
        c + Duration::minutes(15),
    )?;
    std::fs::remove_dir_all(&root)?;

    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(e - Duration::seconds(500), true),
        record_at(q_reply, false),
    ];
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn a_hold_under_request_dependent_page_fills_reads_every_no_hold_reply() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let q_reply = c + Duration::minutes(20);
    let (threads, index) = short_page_fixture(c, q_reply)?;
    let sizes = [PageSize(10)];
    let short = Some((e - Duration::microseconds(1), sizes.as_slice()));
    let no_hold_root = scratch("packing-no-hold")?;
    let held_root = scratch("packing-held")?;
    write_index(&no_hold_root, &index)?;
    write_index(&held_root, &index)?;
    let mut no_hold_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut no_hold = fetch_at(
        &no_hold_root,
        &threads,
        short,
        &mut no_hold_cursor,
        c + Duration::minutes(15),
    )?;
    no_hold.extend(fetch_at(
        &no_hold_root,
        &threads,
        short,
        &mut no_hold_cursor,
        c + Duration::minutes(30),
    )?);
    let mut held_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut held = fetch_at(
        &held_root,
        &threads,
        short,
        &mut held_cursor,
        c + Duration::days(4),
    )?;
    let post_hold = fetch_at(
        &held_root,
        &threads,
        short,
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
    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(e - Duration::seconds(500), true),
        record_at(q_reply, false),
    ];
    no_hold.sort_unstable();
    held.sort_unstable();
    expected.sort_unstable();
    assert_eq!(no_hold, expected, "the no-hold baseline must be complete");
    assert_eq!(held, no_hold, "the hold lost records the no-hold chain stored");
    Ok(())
}

#[test]
fn a_read_back_past_shifted_page_blocks_preserves_the_window_end_records() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let window_end = c + Duration::hours(1);
    let e = c - Duration::hours(48);
    let l = window_end - Duration::hours(48);
    let q_reply = c + Duration::minutes(5);
    let mut threads = vec![Generated {
        parent: c + Duration::minutes(2),
        replies: Vec::new(),
    }];
    for shift in 1..=1_004 {
        threads.push(Generated {
            parent: l - Duration::seconds(2 * shift),
            replies: Vec::new(),
        });
    }
    // Read back from E, each followed block ends one of the first three pages and Q is on the
    // fourth; the 1,004 posts above E move each block to the start of a page read back from L.
    let mut index = ThreadIndex::new();
    for row in 1..=4_500 {
        let parent = e - Duration::seconds(row);
        let replies = if matches!(row, 995..=999 | 1_994..=1_998 | 2_993..=2_997 | 4_500) {
            let latest = c - Duration::days(1);
            update_thread_activity(&mut index, CHANNEL, &slack_ts(parent), &slack_ts(latest))?;
            vec![latest]
        } else if row == 3_500 {
            vec![q_reply]
        } else {
            Vec::new()
        };
        threads.push(Generated { parent, replies });
    }
    let root = scratch("packing-shifted-blocks")?;
    write_index(&root, &index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut actual = fetch_at(&root, &threads, None, &mut cursor, window_end)?;
    std::fs::remove_dir_all(&root)?;

    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(e - Duration::seconds(3_500), true),
        record_at(q_reply, false),
    ];
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn a_short_first_history_page_cannot_hide_a_lost_reply_on_full_pages() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let q_reply = c + Duration::minutes(5);
    let mut threads = vec![Generated {
        parent: c + Duration::minutes(2),
        replies: Vec::new(),
    }];
    let mut index = ThreadIndex::new();
    for row in 1..=2_000 {
        let parent = e - Duration::seconds(row);
        let replies = match row {
            500 | 2_000 => {
                let latest = c - Duration::days(1);
                update_thread_activity(&mut index, CHANNEL, &slack_ts(parent), &slack_ts(latest))?;
                vec![latest]
            }
            1_000 => vec![q_reply],
            _ => Vec::new(),
        };
        threads.push(Generated { parent, replies });
    }
    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(e - Duration::seconds(1_000), true),
        record_at(q_reply, false),
    ];
    expected.sort_unstable();
    let short_first = [PageSize(499), PageSize(999)];
    for (name, schedule) in [
        ("499-first-page", Some(short_first.as_slice())),
        ("full-pages", None),
    ] {
        let root = scratch("packing-first-page-witness")?;
        write_index(&root, &index)?;
        let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut actual = fetch_at(
            &root,
            &threads,
            schedule.map(|sizes| (e - Duration::microseconds(1), sizes)),
            &mut cursor,
            c + Duration::minutes(15),
        )?;
        std::fs::remove_dir_all(&root)?;
        actual.sort_unstable();
        eprintln!("{name}: actual={actual:?}, expected={expected:?}");
        assert_eq!(actual, expected, "{name} loses Q's parent context or reply");
    }
    Ok(())
}
