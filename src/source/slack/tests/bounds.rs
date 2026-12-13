//! A busy channel cannot turn one followed thread into an unlimited history scan.

use super::fixtures::*;
use super::replies::{slack_as_of, Generated};

#[test]
fn a_full_page_read_stops_at_the_unreached_threads_comparator_bound() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let end = c + Duration::minutes(15);
    let channel = "C0EXAMPLE01";
    let parent = e - Duration::seconds(2_001);
    let q = e - Duration::seconds(1_500);
    let mut threads = vec![Generated {
        parent: c + Duration::minutes(2),
        replies: Vec::new(),
    }];
    for row in 1..=2_001 {
        threads.push(Generated {
            parent: e - Duration::seconds(row),
            replies: match row {
                1_500 => vec![c + Duration::minutes(5)],
                2_001 => vec![c - Duration::days(1)],
                _ => Vec::new(),
            },
        });
    }
    let root = scratch("full-page-read-back-bound")?;
    let mut index = ThreadIndex::new();
    update_thread_activity(
        &mut index,
        channel,
        &slack_ts(parent),
        &slack_ts(c - Duration::days(1)),
    )?;
    write_index(&root, &index)?;
    let api = slack_as_of(&threads, end, PageSize(999));
    let mut request = fetch_request(&root, end, vec![channel.to_owned()], Vec::new());
    request.cursors.insert(
        channel.to_owned(),
        c.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(root)?;

    assert_eq!(
        records(&messages)
            .into_iter()
            .map(|record| (record.pointer.clone(), record.context))
            .collect::<Vec<_>>(),
        vec![(
            format!("slack:{channel}/{}", slack_ts(c + Duration::minutes(2))),
            false,
        )],
        "Q at {} lies beyond every one-page comparator run",
        slack_ts(q),
    );
    assert_eq!(
        stream_cursor(&messages, channel),
        Some(end.to_rfc3339_opts(SecondsFormat::Secs, true)),
    );
    assert_eq!(api.history_pages.get(), 2);
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(channel.to_owned(), slack_ts(parent))],
    );
    Ok(())
}

#[test]
fn a_no_cursor_read_keeps_the_short_page_busy_channel_behavior() -> Result<()> {
    let end = at("2026-10-01T00:00:00Z")?;
    let e = end - Duration::hours(48);
    let channel = "C0EXAMPLE01";
    let parent = e - Duration::seconds(201);
    let ordinary = end - Duration::minutes(10);
    let mut threads = vec![Generated {
        parent: ordinary,
        replies: Vec::new(),
    }];
    for row in 1..=201 {
        threads.push(Generated {
            parent: e - Duration::seconds(row),
            replies: match row {
                150 => vec![end - Duration::minutes(5)],
                201 => vec![end - Duration::days(1)],
                _ => Vec::new(),
            },
        });
    }
    let root = scratch("no-cursor-short-page-bound")?;
    let mut index = ThreadIndex::new();
    update_thread_activity(
        &mut index,
        channel,
        &slack_ts(parent),
        &slack_ts(end - Duration::days(1)),
    )?;
    write_index(&root, &index)?;
    let api = slack_as_of(&threads, end, PageSize(10));
    let request = fetch_request(&root, end, vec![channel.to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(root)?;

    assert_eq!(
        records(&messages)
            .into_iter()
            .map(|record| (record.pointer.clone(), record.context))
            .collect::<Vec<_>>(),
        vec![(format!("slack:{channel}/{}", slack_ts(ordinary)), false)],
    );
    assert_eq!(
        stream_cursor(&messages, channel),
        Some(end.to_rfc3339_opts(SecondsFormat::Secs, true)),
    );
    assert_eq!(api.history_pages.get(), 2);
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(channel.to_owned(), slack_ts(parent))],
    );
    Ok(())
}
