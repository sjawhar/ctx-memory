//! Slack fetch tests of where the first-reply and thread horizons count back from.

use super::fixtures::*;

fn assert_records(messages: &[Message], expected: &[(&str, bool)]) {
    let fetched = records(messages);
    assert_eq!(fetched.len(), expected.len());
    for &(timestamp, context) in expected {
        assert!(fetched
            .iter()
            .any(|record| record.pointer.ends_with(timestamp) && record.context == context));
    }
}

#[test]
fn a_stream_with_no_cursor_counts_both_horizons_from_the_window_end() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let channel = "C0EXAMPLE01".to_owned();
    for backfill_hours in [24_u32, 96] {
        let root = scratch("horizons-no-cursor")?;
        let oldest = end - Duration::hours(i64::from(backfill_hours.max(48)));
        let discovered = slack_ts(oldest);
        let outside = slack_ts(oldest - Duration::seconds(1));
        let tracked = slack_ts(end - Duration::days(40));
        let idle = slack_ts(end - Duration::days(41));
        let first_reply = slack_ts(end - Duration::minutes(5));
        let tracked_reply = slack_ts(end - Duration::minutes(10));
        let outside_reply = slack_ts(end - Duration::minutes(7));
        let idle_reply = slack_ts(end - Duration::minutes(8));
        let index = BTreeMap::from([(
            channel.clone(),
            BTreeMap::from([
                (tracked.clone(), slack_ts(end - Duration::days(30))),
                (
                    idle.clone(),
                    slack_ts(end - Duration::days(30) - Duration::seconds(1)),
                ),
            ]),
        )]);
        write_index(&root, &index)?;
        let mut api = FakeSlackApi::default();
        api.histories.insert(
            channel.clone(),
            vec![
                json!({"ts": discovered, "latest_reply": first_reply, "text": "boundary"}),
                json!({"ts": outside, "latest_reply": outside_reply, "text": "outside"}),
            ],
        );
        for (parent, reply) in [
            (&discovered, &first_reply),
            (&outside, &outside_reply),
            (&tracked, &tracked_reply),
            (&idle, &idle_reply),
        ] {
            api.replies_by_thread
                .insert((channel.clone(), parent.clone()), thread(parent, &[reply]));
        }
        let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
        request.backfill_hours = backfill_hours;
        let messages = fetch_messages(&request, &api)?;
        std::fs::remove_dir_all(&root)?;

        assert_eq!(
            *api.history_calls.borrow(),
            vec![(channel.clone(), oldest, end)]
        );
        assert_eq!(
            *api.reply_calls.borrow(),
            vec![
                (channel.clone(), tracked.clone()),
                (channel.clone(), discovered.clone()),
            ]
        );
        assert_records(
            &messages,
            &[
                (&discovered, true),
                (&tracked, true),
                (&first_reply, false),
                (&tracked_reply, false),
            ],
        );
        assert_eq!(
            warnings(&messages),
            vec!["1 tracked thread(s) idle over 30 days not polled"]
        );
        assert_eq!(
            stream_cursor(&messages, &channel),
            Some(end.to_rfc3339_opts(SecondsFormat::Secs, true))
        );
    }
    Ok(())
}

#[test]
fn a_stream_with_a_cursor_counts_both_horizons_from_the_cursor() -> Result<()> {
    let root = scratch("horizons-cursor")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let channel = "C0EXAMPLE01".to_owned();
    let boundary = slack_ts(cursor - Duration::hours(48));
    let outside = slack_ts(cursor - Duration::hours(48) - Duration::seconds(1));
    let tracked = slack_ts(cursor - Duration::days(40));
    let idle = slack_ts(cursor - Duration::days(41));
    let first_reply = slack_ts(cursor + Duration::minutes(5));
    let tracked_reply = slack_ts(cursor + Duration::minutes(10));
    let outside_reply = slack_ts(cursor + Duration::minutes(6));
    let idle_reply = slack_ts(cursor + Duration::minutes(7));
    let at_cursor = slack_ts(cursor);
    let at_end = slack_ts(end);
    let index = BTreeMap::from([(
        channel.clone(),
        BTreeMap::from([
            (tracked.clone(), slack_ts(cursor - Duration::days(30))),
            (
                idle.clone(),
                slack_ts(cursor - Duration::days(30) - Duration::seconds(1)),
            ),
        ]),
    )]);
    write_index(&root, &index)?;
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": boundary, "latest_reply": first_reply, "text": "boundary"}),
            json!({"ts": outside, "latest_reply": outside_reply, "text": "outside"}),
            json!({"ts": at_cursor, "text": "already read"}),
            json!({"ts": at_end, "text": "last in window"}),
        ],
    );
    for (parent, reply) in [
        (&boundary, &first_reply),
        (&outside, &outside_reply),
        (&tracked, &tracked_reply),
        (&idle, &idle_reply),
    ] {
        api.replies_by_thread
            .insert((channel.clone(), parent.clone()), thread(parent, &[reply]));
    }
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel.clone(),
        cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        *api.history_calls.borrow(),
        vec![(channel.clone(), cursor - Duration::hours(48), end)]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![
            (channel.clone(), tracked.clone()),
            (channel.clone(), boundary.clone()),
        ]
    );
    assert_records(
        &messages,
        &[
            (&boundary, true),
            (&tracked, true),
            (&first_reply, false),
            (&tracked_reply, false),
            (&at_end, false),
        ],
    );
    assert_eq!(
        warnings(&messages),
        vec!["1 tracked thread(s) idle over 30 days not polled"]
    );
    assert_eq!(
        stream_cursor(&messages, &channel),
        Some(end.to_rfc3339_opts(SecondsFormat::Secs, true))
    );
    Ok(())
}

#[test]
fn a_thread_poll_shorter_than_48_hours_reads_back_that_long_from_the_cursor() -> Result<()> {
    let root = scratch("horizons-one-day")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let horizon = cursor - Duration::days(1);
    let channel = "C0EXAMPLE01".to_owned();
    let boundary = slack_ts(horizon);
    let outside = slack_ts(horizon - Duration::seconds(1));
    let tracked = slack_ts(cursor - Duration::days(3));
    let idle = slack_ts(cursor - Duration::days(4));
    let first_reply = slack_ts(cursor + Duration::minutes(5));
    let tracked_reply = slack_ts(cursor + Duration::minutes(10));
    let outside_reply = slack_ts(cursor + Duration::minutes(6));
    let idle_reply = slack_ts(cursor + Duration::minutes(7));
    let index = BTreeMap::from([(
        channel.clone(),
        BTreeMap::from([
            (tracked.clone(), slack_ts(horizon)),
            (idle.clone(), slack_ts(horizon - Duration::seconds(1))),
        ]),
    )]);
    write_index(&root, &index)?;
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": boundary, "latest_reply": first_reply, "text": "boundary"}),
            json!({"ts": outside, "latest_reply": outside_reply, "text": "outside"}),
        ],
    );
    for (parent, reply) in [
        (&boundary, &first_reply),
        (&outside, &outside_reply),
        (&tracked, &tracked_reply),
        (&idle, &idle_reply),
    ] {
        api.replies_by_thread
            .insert((channel.clone(), parent.clone()), thread(parent, &[reply]));
    }
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    *request
        .config
        .get_mut("thread_poll_days")
        .context("the request config sets thread_poll_days")? = json!(1);
    request.cursors.insert(
        channel.clone(),
        cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        *api.history_calls.borrow(),
        vec![(channel.clone(), horizon, end)]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![
            (channel.clone(), tracked.clone()),
            (channel.clone(), boundary.clone()),
        ]
    );
    assert_records(
        &messages,
        &[
            (&boundary, true),
            (&tracked, true),
            (&first_reply, false),
            (&tracked_reply, false),
        ],
    );
    assert_eq!(
        warnings(&messages),
        vec!["1 tracked thread(s) idle over 1 days not polled"]
    );
    Ok(())
}

#[test]
fn after_a_long_hold_each_slice_counts_its_horizons_from_its_own_start() -> Result<()> {
    let root = scratch("horizons-successive-slices")?;
    let cursor = at("2026-10-01T00:00:00Z")?;
    let end = cursor + Duration::days(45);
    let channel = "C0EXAMPLE01".to_owned();
    let discovered_at = cursor - Duration::hours(24);
    let discovered = slack_ts(discovered_at);
    let tracked = slack_ts(cursor - Duration::days(40));
    let future = slack_ts(cursor + Duration::days(40));
    let discovered_replies = [3_i64, 10, 17].map(|days| slack_ts(cursor + Duration::days(days)));
    let tracked_replies = [2_i64, 9, 16].map(|days| slack_ts(cursor + Duration::days(days)));
    let [.., discovered_latest] = &discovered_replies;
    let index = BTreeMap::from([(
        channel.clone(),
        BTreeMap::from([(tracked.clone(), slack_ts(cursor - Duration::days(1)))]),
    )]);
    write_index(&root, &index)?;
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![json!({
            "ts": discovered, "latest_reply": discovered_latest, "text": "parent",
        })],
    );
    for (parent, replies) in [
        (&discovered, &discovered_replies),
        (&tracked, &tracked_replies),
    ] {
        let mut answer = thread(parent, replies);
        if parent == &tracked {
            answer.push(json!({"ts": future, "thread_ts": parent, "text": "future reply"}));
        }
        api.replies_by_thread
            .insert((channel.clone(), parent.clone()), answer);
    }
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    request.cursors.insert(
        channel.clone(),
        cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    for (days, (discovered_reply, tracked_reply)) in [7_i64, 14, 21]
        .into_iter()
        .zip(discovered_replies.iter().zip(&tracked_replies))
    {
        let messages = fetch_messages(&request, &api)?;
        assert_records(
            &messages,
            &[
                (&discovered, true),
                (&tracked, true),
                (discovered_reply, false),
                (tracked_reply, false),
            ],
        );
        let next = stream_cursor(&messages, &channel).context("the slice ends successfully")?;
        assert_eq!(
            next,
            (cursor + Duration::days(days)).to_rfc3339_opts(SecondsFormat::Secs, true)
        );
        request.cursors.insert(channel.clone(), next);
        let warned_streams: Vec<Option<&str>> = messages
            .iter()
            .filter_map(|message| match message {
                Message::Warning { stream, .. } => Some(stream.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(warned_streams, vec![Some(channel.as_str())]);
        let written = read_thread_index(&request.state_dir)?;
        let threads = written.get(&channel).context("both threads stay indexed")?;
        assert_eq!(threads.get(&tracked), Some(&future));
        assert_eq!(threads.get(&discovered), Some(discovered_latest));
    }
    std::fs::remove_dir_all(&root)?;

    // Each slice first reads the history from 48 hours before its own start. Once that read
    // begins after `discovered`'s parent, which the index then follows, the slice reads on back
    // to that parent, through the moment before its first read began (`read_back`). The tracked
    // thread's parent is older than each slice's thread horizon, so no read goes back to it.
    let first_read =
        |start: DateTime<Utc>| (start - Duration::hours(48), start + Duration::days(7));
    let read_back = |start: DateTime<Utc>| {
        (
            discovered_at,
            start - Duration::hours(48) - Duration::microseconds(1),
        )
    };
    let [first, second, third] = [0_i64, 7, 14].map(|days| cursor + Duration::days(days));
    assert_slice_requests(
        &api,
        &channel,
        &[
            &[first_read(first)],
            &[first_read(second), read_back(second)],
            &[first_read(third), read_back(third)],
        ],
        &[tracked.as_str(), discovered.as_str()],
    );
    Ok(())
}

/// Checks the history calls of successive slices, each slice's in the order it made them, and
/// that each slice read each thread of `polled` once.
fn assert_slice_requests(
    api: &FakeSlackApi,
    channel: &str,
    slices: &[&[(DateTime<Utc>, DateTime<Utc>)]],
    polled: &[&str],
) {
    let history: Vec<HistoryCall> = slices
        .iter()
        .copied()
        .flatten()
        .map(|&(oldest, latest)| (channel.to_owned(), oldest, latest))
        .collect();
    assert_eq!(*api.history_calls.borrow(), history);
    let reply_calls = api.reply_calls.borrow();
    assert_eq!(reply_calls.len(), polled.len() * slices.len());
    for parent in polled {
        let polls = reply_calls
            .iter()
            .filter(|(called_channel, called)| called_channel == channel && called == parent)
            .count();
        assert_eq!(polls, slices.len(), "polls of thread {parent}");
    }
}

#[test]
fn a_hold_with_a_one_day_thread_poll_reads_first_replies_back_one_day_from_the_held_cursor(
) -> Result<()> {
    let root = scratch("horizons-one-day-hold")?;
    let cursor = at("2026-10-01T00:00:00Z")?;
    let end = cursor + Duration::days(4);
    let channel = "C0EXAMPLE01".to_owned();
    let parent = slack_ts(cursor - Duration::hours(12));
    let boundary = slack_ts(cursor - Duration::days(1));
    let outside = slack_ts(cursor - Duration::days(1) - Duration::seconds(1));
    let reply = slack_ts(cursor + Duration::hours(6));
    let boundary_reply = slack_ts(cursor + Duration::hours(5));
    let outside_reply = slack_ts(cursor + Duration::hours(7));
    let mut api = FakeSlackApi::default();
    api.histories.insert(
        channel.clone(),
        vec![
            json!({"ts": parent, "latest_reply": reply, "text": "question"}),
            json!({"ts": boundary, "latest_reply": boundary_reply, "text": "boundary"}),
            json!({"ts": outside, "latest_reply": outside_reply, "text": "outside"}),
        ],
    );
    for (parent, reply) in [
        (&parent, &reply),
        (&boundary, &boundary_reply),
        (&outside, &outside_reply),
    ] {
        api.replies_by_thread
            .insert((channel.clone(), parent.clone()), thread(parent, &[reply]));
    }
    let mut request = fetch_request(&root, end, vec![channel.clone()], Vec::new());
    *request
        .config
        .get_mut("thread_poll_days")
        .context("the request config sets thread_poll_days")? = json!(1);
    request.cursors.insert(
        channel.clone(),
        cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        *api.history_calls.borrow(),
        vec![(channel.clone(), cursor - Duration::days(1), end)]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![
            (channel.clone(), boundary.clone()),
            (channel.clone(), parent.clone()),
        ]
    );
    assert_records(
        &messages,
        &[
            (&parent, true),
            (&boundary, true),
            (&reply, false),
            (&boundary_reply, false),
        ],
    );
    assert_eq!(warnings(&messages), [] as [&str; 0]);
    assert_eq!(
        stream_cursor(&messages, &channel),
        Some(end.to_rfc3339_opts(SecondsFormat::Secs, true))
    );
    Ok(())
}
