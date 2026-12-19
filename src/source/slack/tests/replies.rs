//! Which threads a fetch reads the replies of: only a thread the history shows a reply in since
//! the channel's cursor, or one the history cannot show, and no reply is lost.

use std::collections::BTreeSet;

use super::fixtures::*;

const CHANNEL: &str = "C0EXAMPLE01";

/// Adds to `api` a message of [`CHANNEL`] posted at `parent` and answered at each of `replies`,
/// oldest first: the history shows the parent, with its `reply_count` and `latest_reply` once
/// it has a reply, and `conversations.replies` the parent and every reply. Returns the
/// parent's timestamp.
fn add_thread(api: &mut FakeSlackApi, parent: DateTime<Utc>, replies: &[DateTime<Utc>]) -> String {
    let parent = slack_ts(parent);
    let shown = match replies.last() {
        Some(latest) => json!({
            "ts": parent,
            "thread_ts": parent,
            "reply_count": replies.len(),
            "latest_reply": slack_ts(*latest),
            "text": "alert",
            "user": "U0EXAMPLE9",
        }),
        None => json!({"ts": parent, "text": "alert", "user": "U0EXAMPLE9"}),
    };
    api.histories
        .entry(CHANNEL.to_owned())
        .or_default()
        .push(shown);
    let mut thread = vec![json!({
        "ts": parent, "thread_ts": parent, "text": "alert", "user": "U0EXAMPLE9",
    })];
    for reply in replies {
        thread.push(json!({
            "ts": slack_ts(*reply), "thread_ts": parent, "text": "resolved", "user": "U0EXAMPLE9",
        }));
    }
    api.replies_by_thread
        .insert((CHANNEL.to_owned(), parent.clone()), thread);
    parent
}

/// A fetch of [`CHANNEL`] for the window ending at `end`, whose cursor is `cursor`, with the
/// thread index `index` as the run before it left it.
fn fetch_after(
    root: &Path,
    end: DateTime<Utc>,
    cursor: DateTime<Utc>,
    index: &ThreadIndex,
    api: &FakeSlackApi,
) -> Result<Vec<Message>> {
    write_index(root, index)?;
    let mut request = fetch_request(root, end, vec![CHANNEL.to_owned()], Vec::new());
    request.cursors.insert(
        CHANNEL.to_owned(),
        cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
    );
    fetch_messages(&request, api)
}

fn stored(messages: &[Message]) -> Vec<(String, bool)> {
    records(messages)
        .iter()
        .map(|record| (record.pointer.clone(), record.context))
        .collect()
}

fn pointer(timestamp: &str) -> String {
    format!("slack:{CHANNEL}/{timestamp}")
}

/// One busy channel: many alert threads, each answered once before the cursor, and one new
/// reply since. The history shows every parent's `latest_reply`, so only the thread with the
/// new reply is read. The 0.4.5 fetch read every tracked thread on every run.
#[test]
fn one_new_reply_among_many_tracked_threads_costs_one_replies_call() -> Result<()> {
    let root = scratch("one-new-reply")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let mut api = FakeSlackApi::default();
    let mut index = ThreadIndex::new();
    let mut answered = None;
    for minute in 0_i64..40 {
        let posted = end - Duration::hours(2) - Duration::minutes(minute);
        let first = posted + Duration::seconds(30);
        let mut replies = vec![first];
        if minute == 7 {
            replies.push(end - Duration::minutes(5));
        }
        let parent = add_thread(&mut api, posted, &replies);
        update_thread_activity(&mut index, CHANNEL, &parent, &slack_ts(first))?;
        if minute == 7 {
            answered = Some(parent);
        }
    }
    let answered = answered.context("the test answered one thread again")?;

    let messages = fetch_after(&root, end, cursor, &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(CHANNEL.to_owned(), answered.clone())]
    );
    assert_eq!(
        stored(&messages),
        vec![
            (pointer(&answered), true),
            (pointer(&slack_ts(end - Duration::minutes(5))), false),
        ]
    );
    assert_successful_window(&messages, CHANNEL)
}

/// A thread is followed for 30 days after its last reply, and its history read shows a parent
/// posted as long ago. A new reply to such a thread is stored, and costs one replies call, not
/// one for every tracked thread.
#[test]
fn a_new_reply_to_a_thread_weeks_old_is_stored_with_one_call() -> Result<()> {
    let root = scratch("old-root-new-reply")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let mut api = FakeSlackApi::default();
    let mut index = ThreadIndex::new();
    let mut answered = None;
    for day in 3_i64..23 {
        let posted = end - Duration::days(day);
        let first = posted + Duration::hours(1);
        let mut replies = vec![first];
        if day == 20 {
            replies.push(end - Duration::minutes(5));
        }
        let parent = add_thread(&mut api, posted, &replies);
        update_thread_activity(&mut index, CHANNEL, &parent, &slack_ts(first))?;
        if day == 20 {
            answered = Some(parent);
        }
    }
    let answered = answered.context("the test answered one thread again")?;

    let messages = fetch_after(&root, end, cursor, &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        stored(&messages),
        vec![
            (pointer(&answered), true),
            (pointer(&slack_ts(end - Duration::minutes(5))), false),
        ]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(CHANNEL.to_owned(), answered)]
    );
    Ok(())
}

/// A reply posted after the window end but before the fetch read the history is left for the
/// next window, while the index already holds it as the thread's latest activity. The next run
/// compares the history's `latest_reply` with the channel's cursor, not with the index, so it
/// still reads the thread and stores the reply.
#[test]
fn a_reply_left_for_the_next_window_is_stored_there() -> Result<()> {
    let root = scratch("reply-next-window")?;
    let first_end = at("2026-10-25T18:00:00Z")?;
    let second_end = first_end + Duration::minutes(15);
    let posted = first_end - Duration::minutes(10);
    let late = first_end + Duration::minutes(1);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, posted, &[late]);

    let first = fetch_after(
        &root,
        first_end,
        first_end - Duration::minutes(15),
        &ThreadIndex::new(),
        &api,
    )?;
    let index = read_thread_index(&root.join("state"))?;
    let second = fetch_after(&root, second_end, first_end, &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(stored(&first), vec![(pointer(&parent), false)]);
    assert_eq!(
        index.get(CHANNEL).and_then(|threads| threads.get(&parent)),
        Some(&slack_ts(late)),
        "the first run indexed the reply it left for the next window"
    );
    assert_eq!(
        stored(&second),
        vec![(pointer(&parent), true), (pointer(&slack_ts(late)), false)]
    );
    Ok(())
}

/// A thread whose parent is older than `thread_poll_days`, but whose last reply is not, is
/// still followed: the history read does not reach its parent, so the thread is read itself.
#[test]
fn a_reply_to_a_thread_whose_parent_is_older_than_the_poll_horizon_is_stored() -> Result<()> {
    let root = scratch("parent-past-horizon")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let posted = end - Duration::days(40);
    let earlier = end - Duration::days(10);
    let new = end - Duration::minutes(5);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, posted, &[earlier, new]);
    let mut index = ThreadIndex::new();
    update_thread_activity(&mut index, CHANNEL, &parent, &slack_ts(earlier))?;

    let messages = fetch_after(&root, end, cursor, &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        stored(&messages),
        vec![(pointer(&parent), true), (pointer(&slack_ts(new)), false)]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(CHANNEL.to_owned(), parent)]
    );
    Ok(())
}

/// A channel's first fetch has no cursor, and the store starts there. A thread whose parent is
/// days older than that start, but inside `thread_poll_days`, gets a reply in the first window.
/// The history is read back over the parent, so the reply is stored with its parent as
/// context, and the index follows the thread from then on.
#[test]
fn a_reply_to_a_thread_older_than_the_store_start_is_stored() -> Result<()> {
    let root = scratch("older-than-start")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let earlier = end - Duration::days(9);
    let new = end - Duration::hours(1);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, end - Duration::days(10), &[earlier, new]);

    let request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    let index = read_thread_index(&root.join("state"))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        stored(&messages),
        vec![(pointer(&parent), true), (pointer(&slack_ts(new)), false)]
    );
    assert_eq!(
        index.get(CHANNEL).and_then(|threads| threads.get(&parent)),
        Some(&slack_ts(new))
    );
    Ok(())
}

/// A message read with no reply is not in the index. Its first reply comes five days later,
/// after the cursor: the history is read back over the message, which now shows the
/// `latest_reply` its first reply gave it, so the reply is stored.
#[test]
fn a_first_reply_days_after_its_message_is_stored() -> Result<()> {
    let root = scratch("late-first-reply")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let cursor = end - Duration::minutes(15);
    let reply = end - Duration::minutes(5);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, cursor - Duration::days(5), &[reply]);

    let messages = fetch_after(&root, end, cursor, &ThreadIndex::new(), &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        stored(&messages),
        vec![(pointer(&parent), true), (pointer(&slack_ts(reply)), false)]
    );
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(CHANNEL.to_owned(), parent)]
    );
    Ok(())
}

/// A first fetch can read a backfill longer than `thread_poll_days`. A reply inside it, to a
/// thread idle since, is still inside the window, so its thread is read and the reply stored.
#[test]
fn a_backfill_longer_than_the_thread_horizon_stores_each_reply_in_it() -> Result<()> {
    let root = scratch("long-backfill")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let reply = end - Duration::days(35);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, end - Duration::days(39), &[reply]);

    let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
    request.backfill_hours = 40 * 24;
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        stored(&messages),
        vec![
            (pointer(&parent), false),
            (pointer(&slack_ts(reply)), false)
        ]
    );
    Ok(())
}

/// A first fetch reads a backfill longer than seven days one slice at a time. Its first slice's
/// history read starts `thread_poll_days` before the backfill start, as a slice that starts
/// from a cursor does, so a reply two days into the slice, to a message posted 15 days before
/// the backfill start, is stored.
#[test]
fn the_first_slice_of_a_long_backfill_reads_back_its_whole_thread_horizon() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    for backfill_days in [20_i64, 40] {
        let root = scratch("long-backfill-horizon")?;
        let start = end - Duration::days(backfill_days);
        let reply = start + Duration::days(2);
        let mut api = FakeSlackApi::default();
        let parent = add_thread(&mut api, start - Duration::days(15), &[reply]);

        let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
        request.backfill_hours = u32::try_from(backfill_days * 24)?;
        let messages = fetch_messages(&request, &api)?;
        std::fs::remove_dir_all(&root)?;

        assert_eq!(
            stored(&messages),
            vec![(pointer(&parent), true), (pointer(&slack_ts(reply)), false)],
            "a backfill of {backfill_days} days"
        );
        assert_eq!(
            *api.history_calls.borrow(),
            vec![(
                CHANNEL.to_owned(),
                start - Duration::days(30),
                start + Duration::days(7)
            )],
            "a backfill of {backfill_days} days"
        );
    }
    Ok(())
}

/// A first fetch reads a 45-day backfill one seven-day slice at a time. The first slice shows a
/// thread whose parent is 25 days before the backfill start and whose reply comes 9 days into
/// the backfill, in the second slice, whose read no longer reaches the parent. The index the
/// first slice saves keeps the thread, since a channel with no cursor counts its retention from
/// the backfill start, so the second slice follows the thread and stores the reply.
#[test]
fn a_thread_a_long_first_backfill_finds_stays_followed_into_its_later_slices() -> Result<()> {
    let root = scratch("long-backfill-index")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let start = end - Duration::days(45);
    let reply = start + Duration::days(9);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, start - Duration::days(25), &[reply]);

    let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
    request.backfill_hours = 45 * 24;
    let mut recorded = Vec::new();
    // Slices end 7, 14, 21, 28, 35 and 42 days after the backfill start, then at the window end.
    for _ in 0..7 {
        let messages = fetch_messages(&request, &api)?;
        recorded.extend(stored(&messages));
        request
            .cursors
            .insert(CHANNEL.to_owned(), moved_cursor(&messages)?);
    }
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        request.cursors.get(CHANNEL),
        Some(&end.to_rfc3339_opts(SecondsFormat::Secs, true))
    );
    assert_eq!(
        recorded,
        vec![(pointer(&parent), true), (pointer(&slack_ts(reply)), false)]
    );
    Ok(())
}

/// A store that moves to this release from one that read the history back 48 hours has a
/// cursor C, and an index that does not follow a thread active then whose parent is 40 days
/// before C. That parent is older than the thread horizon, so no run reads the thread, and its
/// replies after C are lost too. Moving the channel's cursor back 20 days, as a rewind does,
/// reads the history from 30 days before the new cursor: the thread is shown, its replies since
/// that cursor are stored, and the index follows it from then on.
#[test]
fn a_thread_active_at_an_upgrade_is_read_once_the_cursor_moves_back_over_its_parent() -> Result<()>
{
    let root = scratch("upgrade-old-thread")?;
    let c = at("2026-10-25T18:00:00Z")?;
    let end = c + Duration::minutes(15);
    let earlier = c - Duration::days(2);
    let new = c + Duration::minutes(5);
    let mut api = FakeSlackApi::default();
    let parent = add_thread(&mut api, c - Duration::days(40), &[earlier, new]);

    // The limit: from cursor C the history does not reach the parent, and nothing follows it.
    let from_cursor = fetch_after(&root, end, c, &ThreadIndex::new(), &api)?;
    assert_eq!(stored(&from_cursor), Vec::<(String, bool)>::new());
    assert_eq!(*api.reply_calls.borrow(), Vec::<(String, String)>::new());

    // The recovery: the cursor moved back to C minus 20 days, read one slice per fetch.
    let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
    let mut cursor = (c - Duration::days(20)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut recovered = Vec::new();
    for _ in 0..3 {
        request.cursors.insert(CHANNEL.to_owned(), cursor.clone());
        let messages = fetch_messages(&request, &api)?;
        recovered.extend(stored(&messages));
        cursor = moved_cursor(&messages)?;
    }
    let index = read_thread_index(&root.join("state"))?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(cursor, end.to_rfc3339_opts(SecondsFormat::Secs, true));
    assert_eq!(
        recovered,
        vec![
            (pointer(&parent), true),
            (pointer(&slack_ts(earlier)), false),
            (pointer(&slack_ts(new)), false),
        ]
    );
    assert_eq!(
        index.get(CHANNEL).and_then(|threads| threads.get(&parent)),
        Some(&slack_ts(new))
    );
    Ok(())
}

/// A channel with many followed threads is read to the thread horizon page by page: a page shows
/// many parents for one call, and no thread without a new reply is read.
#[test]
fn many_followed_threads_are_checked_a_page_at_a_time() -> Result<()> {
    let root = scratch("read-back-pages")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = FakeSlackApi {
        history_page: PageSize(10),
        ..FakeSlackApi::default()
    };
    let mut index = ThreadIndex::new();
    for quarter in 0_i64..50 {
        let posted = end - Duration::days(3) - Duration::hours(6 * quarter);
        let reply = posted + Duration::minutes(10);
        let parent = add_thread(&mut api, posted, &[reply]);
        update_thread_activity(&mut index, CHANNEL, &parent, &slack_ts(reply))?;
    }

    let messages = fetch_after(&root, end, end - Duration::minutes(15), &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(stored(&messages), Vec::<(String, bool)>::new());
    assert_eq!(*api.reply_calls.borrow(), Vec::<(String, String)>::new());
    // One read from the thread horizon: five pages of ten parents.
    assert_eq!(api.history_calls.borrow().len(), 1);
    assert_eq!(api.history_pages.get(), 5);
    Ok(())
}

/// A channel busy with other messages holds a followed thread's parent many pages back. The
/// history read pages on to the thread horizon, past that parent, whose latest reply is before
/// the cursor, so its thread is not read: the read costs one call per page of the horizon.
#[test]
fn a_busy_channel_is_read_to_its_thread_horizon() -> Result<()> {
    let root = scratch("read-back-busy")?;
    let end = at("2026-10-25T18:00:00Z")?;
    let mut api = FakeSlackApi {
        history_page: PageSize(10),
        ..FakeSlackApi::default()
    };
    let chatter = (0_i64..200).map(|hour| {
        json!({
            "ts": slack_ts(end - Duration::hours(49 + hour)),
            "text": "status",
            "user": "U0EXAMPLE9",
        })
    });
    api.histories
        .entry(CHANNEL.to_owned())
        .or_default()
        .extend(chatter);
    let reply = end - Duration::days(5);
    let parent = add_thread(&mut api, end - Duration::days(20), &[reply]);
    let mut index = ThreadIndex::new();
    update_thread_activity(&mut index, CHANNEL, &parent, &slack_ts(reply))?;

    let messages = fetch_after(&root, end, end - Duration::minutes(15), &index, &api)?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(stored(&messages), Vec::<(String, bool)>::new());
    // 21 pages of ten messages hold the 201 messages since the thread horizon.
    assert_eq!(api.history_calls.borrow().len(), 1);
    assert_eq!(api.history_pages.get(), 21);
    assert_eq!(*api.reply_calls.borrow(), Vec::<(String, String)>::new());
    Ok(())
}

/// A small seeded generator, so each case of the property below is the same on every run.
struct Draw(u64);

impl Draw {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }

    /// Below `bound` seconds.
    fn seconds(&mut self, bound: i64) -> Duration {
        Duration::seconds(i64::try_from(self.below(bound.unsigned_abs())).unwrap_or_default())
    }

    fn pick<T: Copy + Default>(&mut self, choices: &[T]) -> T {
        let count = u64::try_from(choices.len()).unwrap_or(1);
        usize::try_from(self.below(count))
            .ok()
            .and_then(|at| choices.get(at))
            .copied()
            .unwrap_or_default()
    }
}

/// One generated thread: its parent's time and its replies' times, oldest first.
pub(super) struct Generated {
    pub(super) parent: DateTime<Utc>,
    pub(super) replies: Vec<DateTime<Utc>>,
}

/// Writes into `api` a channel of up to 25 threads posted from a minute to 45 days before
/// `end`, each answered up to three times, before and after `start` and after `end`, and
/// returns them with the index a run that read up to `start` could have left: most threads
/// with their latest reply by then, a minute late included.
fn generate(
    draw: &mut Draw,
    api: &mut FakeSlackApi,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<(Vec<Generated>, ThreadIndex)> {
    let mut index = ThreadIndex::new();
    let mut threads = Vec::new();
    let mut used = BTreeSet::new();
    for _ in 0..=draw.below(25) {
        let reach = draw.pick(&[2 * 86_400, 30 * 86_400, 45 * 86_400]);
        let parent = end - Duration::minutes(1) - draw.seconds(reach);
        let mut replies = Vec::new();
        for _ in 0..draw.below(4) {
            let span = (end - parent).num_seconds() + 600;
            replies.push(parent + Duration::seconds(1) + draw.seconds(span));
        }
        replies.sort();
        if !used.insert(slack_ts(parent))
            || replies.iter().any(|reply| !used.insert(slack_ts(*reply)))
        {
            continue;
        }
        let parent_ts = add_thread(api, parent, &replies);
        let known = replies
            .iter()
            .rev()
            .find(|reply| **reply <= start + Duration::minutes(1));
        if let (Some(known), 0..=2) = (known, draw.below(4)) {
            update_thread_activity(&mut index, CHANNEL, &parent_ts, &slack_ts(*known))?;
        }
        threads.push(Generated { parent, replies });
    }
    Ok((threads, index))
}

/// The 0.4.5 fetch's choice of what to store from one channel, run against the same stub as the
/// control. Copied word for word from `src/source/slack/fetch.rs` at tag v0.4.5: the constant
/// `FIRST_REPLY_HOURS` (line 30), the body of `fetch_channel` from its horizon to the end of its
/// replies loop (lines 414-482), `is_thread_parent` (lines 505-517) and `inside_window` (lines
/// 845-848). Three things differ:
/// - the span's times and the configured `thread_poll_days` are arguments;
/// - the history, which 0.4.5 read with one call, is gathered from the stub's pages;
/// - the channel label and the record building around those lines are left out, since they
///   build records from the messages chosen and choose none.
mod v0_4_5 {
    use std::collections::BTreeSet;
    use std::ops::ControlFlow;

    use super::super::fixtures::*;
    use super::pointer;

    const FIRST_REPLY_HOURS: i64 = 48;

    /// Each record 0.4.5 stored, by pointer, and whether it was context.
    pub(super) fn stored(
        api: &FakeSlackApi,
        channel: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        window_end: DateTime<Utc>,
        thread_poll_days: u32,
        thread_index: &mut ThreadIndex,
    ) -> Result<BTreeMap<String, bool>> {
        let horizon = window_end - Duration::days(i64::from(thread_poll_days));
        let first_reply_horizon = (window_end - Duration::hours(FIRST_REPLY_HOURS)).max(horizon);
        let mut history = Vec::new();
        api.history(channel, start.min(first_reply_horizon), end, &mut |page| {
            history.extend(page);
            Ok(ControlFlow::Continue(()))
        })
        .with_context(|| format!("reading Slack history for {channel}"))?;
        let mut reply_parents = BTreeSet::new();
        let mut skipped_threads = 0_usize;
        let mut messages = Vec::new();
        let mut emitted = BTreeSet::new();

        if let Some(tracked) = thread_index.get(channel) {
            for (parent, latest) in tracked {
                let latest_at = slack_timestamp(latest)
                    .with_context(|| format!("parsing tracked Slack thread {channel}/{parent}"))?;
                if latest_at >= horizon {
                    reply_parents.insert(parent.clone());
                } else {
                    skipped_threads += 1;
                }
            }
        }

        for message in history {
            let timestamp = message_timestamp(&message)?;
            if is_thread_parent(&message) {
                if let Some(latest) = message.get("latest_reply").and_then(Value::as_str) {
                    update_thread_activity(thread_index, channel, timestamp, latest)?;
                    if slack_timestamp(latest)? >= horizon {
                        reply_parents.insert(timestamp.to_owned());
                    }
                }
            }
            if inside_window(&message, start, end)? && emitted.insert(timestamp.to_owned()) {
                messages.push(message);
            }
        }

        let mut replies = Vec::new();
        let mut contexts = Vec::new();
        for parent in reply_parents {
            let found = api
                .thread_messages(channel, &parent)
                .with_context(|| format!("reading Slack replies for {channel}/{parent}"))?;
            let mut parent_message = None;
            let mut emitted_reply = false;
            for reply in found {
                let timestamp = message_timestamp(&reply)?;
                if timestamp == parent {
                    parent_message = Some(reply);
                    continue;
                }
                update_thread_activity(thread_index, channel, &parent, timestamp)?;
                if inside_window(&reply, start, end)? && emitted.insert(timestamp.to_owned()) {
                    emitted_reply = true;
                    replies.push(reply);
                }
            }
            if emitted_reply && !emitted.contains(&parent) {
                contexts.push(parent_message.ok_or_else(|| {
                    anyhow!("Slack thread {channel}/{parent} did not return its parent message")
                })?);
            }
        }

        let _ = skipped_threads;
        let mut stored = BTreeMap::new();
        for message in &contexts {
            stored.insert(pointer(message_timestamp(message)?), true);
        }
        for message in messages.iter().chain(&replies) {
            stored.insert(pointer(message_timestamp(message)?), false);
        }
        Ok(stored)
    }

    fn is_thread_parent(message: &Value) -> bool {
        let has_replies = message
            .get("reply_count")
            .and_then(Value::as_u64)
            .is_some_and(|count| count > 0)
            || message
                .get("latest_reply")
                .and_then(Value::as_str)
                .is_some();
        let timestamp = message.get("ts").and_then(Value::as_str);
        let thread = message.get("thread_ts").and_then(Value::as_str);
        has_replies && (thread.is_none() || thread == timestamp)
    }

    fn inside_window(message: &Value, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<bool> {
        let timestamp = slack_timestamp(message_timestamp(message)?)?;
        Ok(timestamp > start && timestamp <= end)
    }
}

/// For generated channels of threads posted from minutes to 45 days ago, answered before and
/// after the cursor and after the window end, the fetch stores every record the 0.4.5 fetch
/// ([`v0_4_5`], its own code run against a copy of the same stub) stored, and reads no thread
/// that fetch did not read, except a thread its horizons, counted from the cursor rather than
/// the window end, newly reach ([`reached_from_the_cursor`]); the records it stores beyond the
/// 0.4.5 fetch's are only those threads'.
#[test]
fn no_reply_the_fetch_that_read_every_thread_stored_is_lost() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    let mut fewer = 0_usize;
    for seed in 1_u64..=300 {
        let mut draw = Draw(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let start = end - Duration::seconds(draw.pick(&[900, 10_800, 259_200]));
        let mut api = FakeSlackApi {
            history_page: PageSize(usize::try_from(1 + draw.below(6))?),
            ..FakeSlackApi::default()
        };
        let (threads, index) = generate(&mut draw, &mut api, start, end)?;
        let control = api.clone();
        let root = scratch("every-thread-read")?;
        let messages = fetch_after(&root, end, start, &index, &api)?;
        std::fs::remove_dir_all(&root)?;
        let before = v0_4_5::stored(&control, CHANNEL, start, end, end, 30, &mut index.clone())?;
        let read_before: BTreeSet<String> = control
            .reply_calls
            .borrow()
            .iter()
            .map(|(_, parent)| parent.clone())
            .collect();
        let stored_now = stored(&messages);
        let now: BTreeMap<String, bool> = stored_now.iter().cloned().collect();
        assert_eq!(
            now.len(),
            stored_now.len(),
            "seed {seed}: a record was stored twice: {stored_now:?}"
        );
        let read_now: BTreeSet<String> = api
            .reply_calls
            .borrow()
            .iter()
            .map(|(_, parent)| parent.clone())
            .collect();

        for (record, context) in &before {
            assert_eq!(
                now.get(record),
                Some(context),
                "seed {seed}: {record} was lost"
            );
        }
        let reached = reached_from_the_cursor(&threads, &index, start, end)?;
        for parent in read_now.difference(&read_before) {
            assert!(
                reached.contains(parent),
                "seed {seed}: {parent} was read though the 0.4.5 fetch did not read it"
            );
        }
        let read_only_now = |record: &String| {
            threads.iter().any(|thread| {
                let parent = slack_ts(thread.parent);
                !read_before.contains(&parent)
                    && read_now.contains(&parent)
                    && (record == &pointer(&parent)
                        || thread
                            .replies
                            .iter()
                            .any(|reply| record == &pointer(&slack_ts(*reply))))
            })
        };
        for record in now.keys().filter(|record| !before.contains_key(*record)) {
            assert!(
                read_only_now(record),
                "seed {seed}: {record} is stored but belongs to no thread read only now"
            );
        }
        fewer += read_before.len().saturating_sub(read_now.len());
    }
    assert!(
        fewer > 0,
        "no generated channel read fewer threads than before"
    );
    Ok(())
}

/// The threads of `threads` that a fetch from cursor `start`, which starts from `index`, can
/// read and the 0.4.5 fetch, which counts its horizons from the window end `end`, cannot:
/// - a thread the index follows for 30 days after its last reply counted from the cursor, but
///   not counted from the window end;
/// - a thread with a reply since the cursor whose parent the 0.4.5 history read, from the
///   earlier of the cursor and 48 hours before the window end, does not show, but the fetch's
///   history read, from its thread horizon 30 days before the cursor, does.
fn reached_from_the_cursor(
    threads: &[Generated],
    index: &ThreadIndex,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<BTreeSet<String>> {
    let horizon = start - Duration::days(30);
    let mut reached = BTreeSet::new();
    for (parent, latest) in index.get(CHANNEL).into_iter().flatten() {
        let latest_at = slack_timestamp(latest)?;
        if (horizon..end - Duration::days(30)).contains(&latest_at) {
            reached.insert(parent.clone());
        }
    }
    let shown_before = start.min(end - Duration::hours(48));
    for thread in threads {
        if (horizon..shown_before).contains(&thread.parent)
            && thread.replies.last().is_some_and(|newest| *newest > start)
        {
            reached.insert(slack_ts(thread.parent));
        }
    }
    Ok(reached)
}

/// Slack as a read at `seen` shows the generated `threads`: each thread posted by then, with
/// only the replies posted by then, and `latest_reply` the newest of those.
pub(super) fn slack_as_of(
    threads: &[Generated],
    seen: DateTime<Utc>,
    page: PageSize,
) -> FakeSlackApi {
    let mut api = FakeSlackApi {
        history_page: page,
        ..FakeSlackApi::default()
    };
    for thread in threads.iter().filter(|thread| thread.parent <= seen) {
        let visible: Vec<_> = thread
            .replies
            .iter()
            .copied()
            .filter(|reply| *reply <= seen)
            .collect();
        add_thread(&mut api, thread.parent, &visible);
    }
    api
}

/// What a chain of fetches did against the 0.4.5 selection: the replies 0.4.5 stored that the
/// chain never stored, and the replies the chain stored more than once.
struct Chained {
    lost: Vec<String>,
    doubled: Vec<String>,
}

/// Runs 120 fetches of one channel of 60 generated threads, six hours apart, each read three
/// minutes after its window end, through this fetch, which carries its index on disk from run
/// to run, and through the 0.4.5 selection ([`v0_4_5`]), whose index is never pruned. Run `i`
/// reads with `thread_poll_days` `poll_days(i)`.
fn chain(seed: u64, page: PageSize, poll_days: &dyn Fn(i64) -> u32) -> Result<Chained> {
    const RUNS: i64 = 120;
    let every = Duration::hours(6);
    let first_end = at("2026-10-01T00:00:00Z")?;
    let last_end = first_end + Duration::hours(6 * (RUNS - 1));
    let mut draw = Draw(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut threads = Vec::new();
    let mut used = BTreeSet::new();
    for _ in 0..60 {
        let span = (last_end - first_end).num_seconds() + 40 * 86_400;
        let parent = first_end - Duration::days(35) + draw.seconds(span);
        let mut replies = Vec::new();
        for _ in 0..draw.below(5) {
            let reach = draw.pick(&[3_600, 86_400, 5 * 86_400, 20 * 86_400, 40 * 86_400]);
            replies.push(parent + Duration::seconds(1) + draw.seconds(reach));
        }
        replies.sort();
        if !used.insert(slack_ts(parent))
            || replies.iter().any(|reply| !used.insert(slack_ts(*reply)))
        {
            continue;
        }
        threads.push(Generated { parent, replies });
    }
    let root = scratch("fetch-chain")?;
    let mut control_index = ThreadIndex::new();
    let mut cursor = first_end - Duration::hours(24);
    let mut stored_now: BTreeMap<String, usize> = BTreeMap::new();
    let mut stored_before = BTreeSet::new();
    for run in 0..RUNS {
        let end = first_end + every * i32::try_from(run)?;
        let api = slack_as_of(&threads, end + Duration::minutes(3), page);
        let control = api.clone();
        let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
        request
            .config
            .as_object_mut()
            .context("the configuration is an object")?
            .insert("thread_poll_days".to_owned(), json!(poll_days(run)));
        request.cursors.insert(
            CHANNEL.to_owned(),
            cursor.to_rfc3339_opts(SecondsFormat::Secs, true),
        );
        for (pointer, context) in stored(&fetch_messages(&request, &api)?) {
            if !context {
                *stored_now.entry(pointer).or_default() += 1;
            }
        }
        let before = v0_4_5::stored(
            &control,
            CHANNEL,
            cursor,
            end,
            end,
            poll_days(run),
            &mut control_index,
        )?;
        stored_before.extend(
            before
                .into_iter()
                .filter(|(_, context)| !context)
                .map(|(pointer, _)| pointer),
        );
        cursor = end;
    }
    std::fs::remove_dir_all(&root)?;
    Ok(Chained {
        lost: stored_before
            .into_iter()
            .filter(|pointer| !stored_now.contains_key(pointer))
            .collect(),
        doubled: stored_now
            .into_iter()
            .filter(|(_, times)| *times > 1)
            .map(|(pointer, _)| pointer)
            .collect(),
    })
}

/// The seeds each chain test runs: enough channels for the losses the lowered setting caused
/// (65 replies in 25 of 40 seeds in review) to show, few enough for CI.
const CHAIN_SEEDS: std::ops::RangeInclusive<u64> = 1..=12;

/// Many fetches in a row, the index carried on disk between them, store every reply the 0.4.5
/// fetch stored and none twice, with Slack's largest page and with pages of two messages.
#[test]
fn a_chain_of_fetches_stores_every_reply_the_0_4_5_fetch_stored() -> Result<()> {
    for page in [PageSize(999), PageSize(2)] {
        for seed in CHAIN_SEEDS {
            let Chained { lost, doubled } = chain(seed, page, &|_| 30)?;
            assert_eq!(
                (lost, doubled),
                (Vec::new(), Vec::new()),
                "seed {seed}, {page:?}"
            );
        }
    }
    Ok(())
}

/// An operator can lower `thread_poll_days` for a while, as a slow fetch invites, and raise it
/// again. The threads idle past the lower setting are not read meanwhile, but the index must
/// keep them, so that once the setting is back they are read as 0.4.5 read them.
#[test]
fn a_chain_of_fetches_loses_nothing_when_thread_poll_days_drops_for_a_while() -> Result<()> {
    let lowered = |run: i64| if (20..24).contains(&run) { 2 } else { 30 };
    for seed in CHAIN_SEEDS {
        let Chained { lost, doubled } = chain(seed, PageSize(999), &lowered)?;
        assert_eq!((lost, doubled), (Vec::new(), Vec::new()), "seed {seed}");
    }
    Ok(())
}

/// Window ends one after another, from 15 minutes to 9 days apart, so that some windows are cut
/// at the 7-day slice.
fn window_ends(draw: &mut Draw) -> Result<Vec<DateTime<Utc>>> {
    let mut ends = vec![at("2026-10-01T00:00:00Z")?];
    for _ in 0..(8 + draw.below(16)) {
        let gap = draw.pick(&[
            900, 900, 900, 3_600, 10_800, 86_400, 259_200, 518_400, 777_600,
        ]);
        let last = *ends.last().context("a window end")?;
        let fraction = Duration::milliseconds(draw.pick(&[0_i64, 0, 250, 999]));
        ends.push(last + Duration::seconds(gap) + fraction);
    }
    Ok(ends)
}

/// Up to 30 threads posted from 40 days before the first window end to the last, some of them,
/// and some of their replies, exactly at a window end.
fn threads_around(draw: &mut Draw, ends: &[DateTime<Utc>]) -> Result<Vec<Generated>> {
    let first = *ends.first().context("a window end")?;
    let last = *ends.last().context("a window end")?;
    let from = first - Duration::days(40);
    let mut threads = Vec::new();
    let mut used = BTreeSet::new();
    for _ in 0..=draw.below(30) {
        let parent = if draw.below(6) == 0 {
            draw.pick(ends)
        } else {
            from + draw.seconds((last - from).num_seconds())
        };
        let mut replies = Vec::new();
        for _ in 0..draw.below(5) {
            let later: Vec<_> = ends.iter().copied().filter(|end| *end > parent).collect();
            replies.push(if !later.is_empty() && draw.below(4) == 0 {
                draw.pick(&later)
            } else {
                parent
                    + Duration::seconds(1)
                    + draw.seconds((last - parent).num_seconds() + 600)
                    + Duration::milliseconds(draw.pick(&[0_i64, 0, 500]))
            });
        }
        replies.sort();
        if !used.insert(parent) || replies.iter().any(|reply| !used.insert(*reply)) {
            continue;
        }
        threads.push(Generated { parent, replies });
    }
    Ok(threads)
}

/// The cursor a fetch moved `CHANNEL`'s stream to, which must have ended Ok.
fn moved_cursor(messages: &[Message]) -> Result<String> {
    messages
        .iter()
        .find_map(|message| match message {
            Message::StreamEnd {
                stream,
                status: StreamStatus::Ok,
                cursor: Some(cursor),
                ..
            } if stream == CHANNEL => Some(cursor.clone()),
            _ => None,
        })
        .with_context(|| format!("{CHANNEL} did not end Ok: {messages:?}"))
}

/// Windows fetched one after another, each against a Slack that shows only what was posted by
/// its read, up to two minutes after the window end, with replies exactly at window ends and
/// windows cut at the 7-day slice. In each window the fetch stores every record the 0.4.5
/// selection stores, and no record twice; across the windows it stores each message once.
#[test]
fn consecutive_windows_store_each_message_once_and_lose_none() -> Result<()> {
    let (mut at_window_end, mut calls_saved) = (0_usize, 0_usize);
    for seed in 1_u64..=150 {
        let mut draw = Draw(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let ends = window_ends(&mut draw)?;
        let threads = threads_around(&mut draw, &ends)?;
        let first = *ends.first().context("a window end")?;
        at_window_end += threads
            .iter()
            .flat_map(|thread| &thread.replies)
            .filter(|reply| ends.contains(reply))
            .count();
        let root = scratch("consecutive-windows")?;
        let mut index = ThreadIndex::new();
        for thread in &threads {
            let known = thread.replies.iter().rev().find(|reply| **reply <= first);
            if let (Some(known), 0..=2) = (known, draw.below(4)) {
                update_thread_activity(
                    &mut index,
                    CHANNEL,
                    &slack_ts(thread.parent),
                    &slack_ts(*known),
                )?;
            }
        }
        write_index(&root, &index)?;
        let mut cursor = first.to_rfc3339_opts(SecondsFormat::Secs, true);
        // Where the 0.4.5 selection has stored through: each window's exact end, whatever
        // cursor the fetch wrote, so a cursor that falls short shows as a message stored twice.
        let mut through = first;
        let (mut stored_once, mut stored_once_before) = (BTreeSet::new(), BTreeSet::new());
        for &window_end in ends.iter().skip(1) {
            let start = slack_cursor(&cursor)?;
            let end = (start + Duration::days(7)).min(window_end);
            let end_before = (through + Duration::days(7)).min(window_end);
            let read_at = window_end + Duration::seconds(draw.pick(&[0_i64, 0, 30, 120]));
            let page = PageSize(usize::try_from(1 + draw.below(6))?);
            let api = slack_as_of(&threads, read_at, page);
            let control = api.clone();
            let mut request =
                fetch_request(&root, window_end, vec![CHANNEL.to_owned()], Vec::new());
            request.cursors.insert(CHANNEL.to_owned(), cursor.clone());
            let messages = fetch_messages(&request, &api)?;
            let now = stored(&messages);
            let now_once: BTreeMap<String, bool> = now.iter().cloned().collect();
            assert_eq!(
                now_once.len(),
                now.len(),
                "seed {seed}: stored twice: {now:?}"
            );
            let before = v0_4_5::stored(
                &control, CHANNEL, through, end_before, window_end, 30, &mut index,
            )?;
            through = end_before;
            for (pointer, context) in &before {
                assert_eq!(
                    now_once.get(pointer),
                    Some(context),
                    "seed {seed}, window {start}..{end}: {pointer} was lost"
                );
                if !context {
                    assert!(
                        stored_once_before.insert(pointer.clone()),
                        "seed {seed}: the 0.4.5 selection stored {pointer} twice"
                    );
                }
            }
            for (pointer, _) in now.iter().filter(|(_, context)| !context) {
                assert!(
                    stored_once.insert(pointer.clone()),
                    "seed {seed}: {pointer} was stored in two windows"
                );
            }
            calls_saved += control
                .reply_calls
                .borrow()
                .len()
                .saturating_sub(api.reply_calls.borrow().len());
            cursor = moved_cursor(&messages)?;
            // The cursor never passes the window end, and stays within its second.
            let moved = slack_cursor(&cursor)?;
            assert!(
                moved <= end && end - moved < Duration::seconds(1),
                "seed {seed}: the cursor {cursor} is not at {end}"
            );
        }
        std::fs::remove_dir_all(&root)?;
    }
    assert!(at_window_end > 0, "no reply fell exactly at a window end");
    assert!(calls_saved > 0, "no window read fewer threads than 0.4.5");
    Ok(())
}

/// A channel's first fetch, with no cursor, starts the store; fetches from 15 minutes to a day
/// apart follow it for five days, each against a Slack that shows only what was posted by its
/// read. Every message posted after the store start is stored once: each reply to a thread
/// whose parent is up to 25 days older than the store start, and each first reply that came
/// days after its message, included. Every parent here stays inside `thread_poll_days` of each
/// fetch's cursor.
#[test]
fn every_reply_to_a_thread_inside_the_thread_horizon_is_stored_once() -> Result<()> {
    for seed in 1_u64..=40 {
        let mut draw = Draw(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let first = at("2026-12-08T07:00:00Z")?;
        let mut ends = vec![first];
        loop {
            let last = *ends.last().context("a window end")?;
            let next = last
                + Duration::seconds(draw.pick(&[900, 900, 900, 3_600, 21_600, 86_400]))
                + Duration::milliseconds(draw.pick(&[0_i64, 0, 250, 999]));
            if next > first + Duration::days(5) {
                break;
            }
            ends.push(next);
        }
        let last = *ends.last().context("a window end")?;
        let from = first - Duration::days(25);
        let mut threads = Vec::new();
        let mut used = BTreeSet::new();
        for _ in 0..=draw.below(30) {
            let parent = from + draw.seconds((last - from).num_seconds());
            let mut replies = Vec::new();
            for _ in 0..draw.below(5) {
                let span = (last - parent).num_seconds() + 600;
                replies.push(parent + Duration::seconds(1) + draw.seconds(span));
            }
            replies.sort();
            if !used.insert(parent) || replies.iter().any(|reply| !used.insert(*reply)) {
                continue;
            }
            threads.push(Generated { parent, replies });
        }
        // The first fetch reads the 24-hour backfill `fetch_request` asks for.
        let store_start = first - Duration::hours(24);
        let posted_since_start: BTreeSet<String> = threads
            .iter()
            .flat_map(|thread| std::iter::once(thread.parent).chain(thread.replies.clone()))
            .filter(|posted| *posted > store_start && *posted <= last)
            .map(|posted| pointer(&slack_ts(posted)))
            .collect();

        let root = scratch("inside-horizon")?;
        let mut cursor = None;
        let mut stored_once = BTreeSet::new();
        for &end in &ends {
            let read_at = end + Duration::seconds(draw.pick(&[0_i64, 0, 30, 120]));
            let page = draw.pick(&[PageSize(999), PageSize(1), PageSize(3)]);
            let api = slack_as_of(&threads, read_at, page);
            let mut request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
            if let Some(cursor) = &cursor {
                request
                    .cursors
                    .insert(CHANNEL.to_owned(), String::clone(cursor));
            }
            let messages = fetch_messages(&request, &api)?;
            for (pointer, _) in stored(&messages)
                .into_iter()
                .filter(|(_, context)| !context)
            {
                assert!(
                    stored_once.insert(pointer.clone()),
                    "seed {seed}: {pointer} was stored twice"
                );
            }
            cursor = Some(moved_cursor(&messages)?);
        }
        std::fs::remove_dir_all(&root)?;

        let never_stored: Vec<&String> = posted_since_start.difference(&stored_once).collect();
        let before_start: Vec<&String> = stored_once.difference(&posted_since_start).collect();
        assert_eq!(
            (never_stored, before_start),
            (Vec::new(), Vec::new()),
            "seed {seed}: (never stored, stored though posted before the store start)"
        );
    }
    Ok(())
}

/// A stream cursor as the fetch writes it, an RFC 3339 time.
fn slack_cursor(cursor: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(cursor)
        .with_context(|| format!("parsing cursor {cursor}"))?
        .with_timezone(&Utc))
}
