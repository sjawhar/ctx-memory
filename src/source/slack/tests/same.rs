//! Complete record comparisons with no hold, including both cursor-relative bands.

use super::fixtures::*;
use super::timeline::{cursor_differences, record_differences, Fetch, Post, RecordPair, Timeline};

#[test]
fn with_no_hold_a_fetch_reads_the_window_end_records_and_the_replies_counted_from_the_cursor(
) -> Result<()> {
    no_hold(30)
}

#[test]
fn with_a_one_day_thread_poll_the_first_replies_are_counted_one_day_from_the_cursor() -> Result<()>
{
    no_hold(1)
}

/// S is followed, and its parent is old enough that only a thread horizon counted from the cursor
/// still reaches it. Q, posted ten days before cursor C, gets its first reply after C: the history
/// read back to the thread horizon shows Q again with it.
#[test]
fn with_no_hold_a_message_ten_days_old_is_shown_again_with_its_first_reply() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let s = c - Duration::days(30) + Duration::minutes(5);
    let s_reply = c - Duration::days(2);
    let q = c - Duration::days(10);
    let q_reply = c + Duration::minutes(5);
    let plain = c + Duration::minutes(10);
    let channel = "C0EXAMPLE01";
    let ends = [c, c + Duration::minutes(15), c + Duration::minutes(30)];
    let api = Timeline::new(
        c,
        BTreeMap::from([(
            channel.to_owned(),
            vec![
                Post {
                    ts: s,
                    replies: vec![s_reply],
                },
                Post {
                    ts: q,
                    replies: vec![q_reply],
                },
                Post {
                    ts: plain,
                    replies: Vec::new(),
                },
            ],
        )]),
    );
    let root = scratch("no-hold-read-back")?;
    write_index(
        &root,
        &BTreeMap::from([(
            channel.to_owned(),
            BTreeMap::from([(slack_ts(s), slack_ts(s_reply))]),
        )]),
    )?;
    let mut request = fetch_request(&root, c, vec![channel.to_owned()], Vec::new());
    // Each fetch's records under the window-end rule, then the ones its cursor adds.
    let expected = [
        (Vec::new(), Vec::new()),
        (vec![(plain, false)], vec![(q, true), (q_reply, false)]),
        (Vec::new(), Vec::new()),
    ];
    let mut fetches: Vec<Fetch> = Vec::with_capacity(ends.len());
    for ((number, end), (window_end, from_cursor)) in (1_u32..).zip(ends).zip(expected) {
        if let Some(previous) = fetches.last() {
            let cursor = stream_cursor(&previous.messages, channel)
                .context("the fetch before returns a cursor")?;
            request.cursors.insert(channel.to_owned(), cursor);
        }
        request.window_end = end;
        api.clock.set(end);
        fetches.push(Fetch {
            name: format!("fetch {number}"),
            messages: fetch_messages(&request, &api)?,
            window_end,
            from_cursor,
        });
    }
    std::fs::remove_dir_all(&root)?;

    let mut reports = record_differences(&fetches);
    reports.extend(cursor_differences(&fetches, channel, &ends));
    assert!(reports.is_empty(), "{}", reports.join("\n"));
    Ok(())
}

fn no_hold(thread_poll_days: u32) -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let w = c + Duration::minutes(15);
    let w2 = c + Duration::minutes(30);
    let poll = Duration::days(i64::from(thread_poll_days));
    // The history is read back the whole thread horizon.
    let h = poll;
    let channel = "C0EXAMPLE01";
    let other = "C0EXAMPLE02";
    let root = scratch(&format!("no-hold-{thread_poll_days}"))?;
    write_index(
        &root,
        &BTreeMap::from([(
            channel.to_owned(),
            BTreeMap::from([
                (
                    slack_ts(c - Duration::days(40)),
                    slack_ts(c - poll + Duration::minutes(6)),
                ),
                (
                    slack_ts(c - Duration::days(41)),
                    slack_ts(c - poll - Duration::hours(2)),
                ),
            ]),
        )]),
    )?;
    let api = no_hold_timeline(c, h, poll);
    let mut request = fetch_request(&root, c, vec![channel.to_owned()], Vec::new());
    *request
        .config
        .get_mut("thread_poll_days")
        .context("the request config sets thread_poll_days")? = json!(thread_poll_days);
    let mut fetches: Vec<Fetch> = Vec::with_capacity(3);
    for ((number, end), (window_end, from_cursor)) in [(1, c), (2, w), (3, w2)]
        .into_iter()
        .zip(expected_records(c, h, poll))
    {
        if number == 2 {
            *request
                .config
                .get_mut("channels")
                .context("the request config sets channels")? = json!([channel, other]);
        }
        if let Some(previous) = fetches.last() {
            request.cursors = previous
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::StreamEnd {
                        stream,
                        cursor: Some(cursor),
                        ..
                    } => Some((stream.clone(), cursor.clone())),
                    _ => None,
                })
                .collect();
        }
        request.window_end = end;
        api.clock.set(request.window_end);
        fetches.push(Fetch {
            name: format!("fetch {number}"),
            messages: fetch_messages(&request, &api)?,
            window_end,
            from_cursor,
        });
    }
    std::fs::remove_dir_all(&root)?;

    let mut reports = record_differences(&fetches);
    reports.extend(cursor_differences(&fetches, channel, &[c, w, w2]));
    reports.extend(history_differences(&api, c, h));
    let expected_warning =
        format!("1 tracked thread(s) idle over {thread_poll_days} days not polled");
    // The index keeps a thread for `thread_poll_days` or 30 days, whichever is longer, after its
    // last reply, counted back from the channel's cursor, or from the backfill start, 24 hours
    // before the window end, for a channel with no cursor. Each fetch warns of S2 while the index
    // still holds it. The first fetch has no cursor, so with `thread_poll_days` 30 its save keeps
    // S2, last answered 30 days and 2 hours before C, and the second fetch warns too; that
    // fetch, from cursor C, drops it. With 1, every save keeps S2 and each fetch warns.
    let s2_last = c - poll - Duration::hours(2);
    let retention = poll.max(Duration::days(30));
    // Where the saves before each fetch counted back from: the first fetch's backfill start, then
    // the second fetch's cursor.
    let save_bases = [c - Duration::hours(24), c];
    for (number, fetch) in (1_usize..).zip(&fetches) {
        let held = save_bases
            .iter()
            .take(number - 1)
            .all(|base| s2_last >= *base - retention);
        let expected: Vec<&str> = if held {
            vec![expected_warning.as_str()]
        } else {
            Vec::new()
        };
        let actual = warnings(&fetch.messages);
        if actual != expected {
            reports.push(format!(
                "{}: warnings expected {expected:?}, got {actual:?}",
                fetch.name
            ));
        }
    }
    assert!(reports.is_empty(), "{}", reports.join("\n"));
    Ok(())
}

fn expected_records(
    c: DateTime<Utc>,
    h: Duration,
    poll: Duration,
) -> [(Vec<RecordPair>, Vec<RecordPair>); 3] {
    let boundary = c - h + Duration::minutes(5);
    let s = c - Duration::days(40);
    let recent = c - Duration::hours(2);
    let w = c + Duration::minutes(15);
    let one_day = poll == Duration::days(1);
    let mut first = vec![(c - Duration::hours(1), false), (recent, false)];
    if one_day {
        first.extend([
            (boundary, false),
            (c - poll + Duration::minutes(6), false),
            (s, true),
        ]);
    }
    [
        (first, Vec::new()),
        (
            vec![
                (c + Duration::minutes(1), false),
                (c + Duration::minutes(3), false),
                (recent, true),
                (w - Duration::hours(1), false),
                (w - Duration::hours(2), false),
                (w - h + Duration::hours(4), !one_day),
            ],
            vec![
                (c + Duration::minutes(5), false),
                (c + Duration::minutes(12), false),
                (c + Duration::minutes(10), false),
                (boundary, true),
                (s, true),
            ],
        ),
        (
            vec![
                (c + Duration::minutes(16), false),
                (c + Duration::minutes(25), false),
            ],
            vec![
                (c + Duration::minutes(20), false),
                (c + Duration::minutes(22), false),
                (boundary, true),
                (s, true),
            ],
        ),
    ]
}

fn history_differences(api: &Timeline, c: DateTime<Utc>, h: Duration) -> Vec<String> {
    let w = c + Duration::minutes(15);
    let w2 = c + Duration::minutes(30);
    let mut reports = Vec::new();
    let calls = api.history_calls.borrow();
    for (name, channel, end, expected) in [
        ("fetch 2", "C0EXAMPLE02", w, w - Duration::hours(24) - h),
        ("fetch 2", "C0EXAMPLE01", w, c - h),
        ("fetch 3", "C0EXAMPLE01", w2, w - h),
    ] {
        let actual: Vec<_> = calls
            .iter()
            .filter_map(|(called, oldest, latest)| {
                (called == channel && *latest == end).then_some(*oldest)
            })
            .collect();
        if actual != [expected] {
            reports.push(format!(
                "{name}: {channel} history oldest expected [{expected}], got {actual:?}"
            ));
        }
    }
    reports
}

fn no_hold_timeline(c: DateTime<Utc>, h: Duration, poll: Duration) -> Timeline {
    let w = c + Duration::minutes(15);
    Timeline::new(
        c,
        BTreeMap::from([
            (
                "C0EXAMPLE01".to_owned(),
                vec![
                    Post {
                        ts: c - Duration::hours(1),
                        replies: Vec::new(),
                    },
                    Post {
                        ts: c + Duration::minutes(1),
                        replies: Vec::new(),
                    },
                    Post {
                        ts: c + Duration::minutes(16),
                        replies: Vec::new(),
                    },
                    Post {
                        ts: c - Duration::hours(2),
                        replies: vec![c + Duration::minutes(3)],
                    },
                    Post {
                        ts: c - h + Duration::minutes(5),
                        replies: vec![
                            c + Duration::minutes(5),
                            c + Duration::minutes(12),
                            c + Duration::minutes(20),
                        ],
                    },
                    Post {
                        ts: c - Duration::days(40),
                        replies: vec![
                            c - poll + Duration::minutes(6),
                            c + Duration::minutes(10),
                            c + Duration::minutes(22),
                        ],
                    },
                    Post {
                        ts: c - h - Duration::hours(1),
                        replies: vec![c + Duration::minutes(7)],
                    },
                    Post {
                        ts: c - Duration::days(41),
                        replies: vec![c - poll - Duration::hours(2), c + Duration::minutes(8)],
                    },
                ],
            ),
            (
                "C0EXAMPLE02".to_owned(),
                vec![
                    Post {
                        ts: w - Duration::hours(1),
                        replies: Vec::new(),
                    },
                    Post {
                        ts: w - h + Duration::hours(4),
                        replies: vec![w - Duration::hours(2)],
                    },
                    Post {
                        ts: c + Duration::minutes(25),
                        replies: Vec::new(),
                    },
                ],
            ),
        ]),
    )
}
