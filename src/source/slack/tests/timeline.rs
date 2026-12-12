//! Invented Slack timelines and complete per-fetch regression reports.

use std::cmp::Reverse;

use super::fixtures::*;

pub(super) struct Post {
    pub(super) ts: DateTime<Utc>,
    pub(super) replies: Vec<DateTime<Utc>>,
}

impl Post {
    fn message(&self, clock: DateTime<Utc>) -> Value {
        let mut fields = serde_json::Map::with_capacity(5);
        let timestamp = slack_ts(self.ts);
        fields.insert("ts".to_owned(), json!(timestamp));
        fields.insert("text".to_owned(), json!("post"));
        let count = self.replies.partition_point(|&reply| reply <= clock);
        if let Some(&latest) = self.replies.iter().take(count).next_back() {
            fields.insert("thread_ts".to_owned(), json!(timestamp));
            fields.insert("reply_count".to_owned(), json!(count));
            fields.insert("latest_reply".to_owned(), json!(slack_ts(latest)));
        }
        Value::Object(fields)
    }
}

pub(super) struct Timeline {
    pub(super) clock: Cell<DateTime<Utc>>,
    channels: BTreeMap<String, Vec<Post>>,
    pub(super) history_calls: RefCell<Vec<HistoryCall>>,
    pub(super) reply_calls: RefCell<Vec<(String, String)>>,
}

impl Timeline {
    pub(super) fn new(clock: DateTime<Utc>, mut channels: BTreeMap<String, Vec<Post>>) -> Self {
        for posts in channels.values_mut() {
            posts.sort_unstable_by_key(|post| Reverse(post.ts));
            for post in posts {
                post.replies.sort_unstable();
            }
        }
        Self {
            clock: Cell::new(clock),
            channels,
            history_calls: RefCell::new(Vec::new()),
            reply_calls: RefCell::new(Vec::new()),
        }
    }
}

impl SlackApi for Timeline {
    /// Answers in one page, as Slack does for a range shorter than its page size; a range with
    /// no message is one empty page.
    fn history(
        &self,
        channel: &str,
        oldest: DateTime<Utc>,
        latest: DateTime<Utc>,
        page: &mut HistoryPage<'_>,
    ) -> Result<()> {
        self.history_calls
            .borrow_mut()
            .push((channel.to_owned(), oldest, latest));
        let clock = self.clock.get();
        let found = self
            .channels
            .get(channel)
            .into_iter()
            .flatten()
            .filter(|post| oldest <= post.ts && post.ts <= latest && post.ts <= clock)
            .map(|post| post.message(clock))
            .collect();
        // One page holds every message, so there is no next page to stop.
        let _ = page(found)?;
        Ok(())
    }

    fn thread_messages(&self, channel: &str, thread_ts: &str) -> Result<Vec<Value>> {
        self.reply_calls
            .borrow_mut()
            .push((channel.to_owned(), thread_ts.to_owned()));
        let timestamp = slack_timestamp(thread_ts)?;
        let clock = self.clock.get();
        let post = self
            .channels
            .get(channel)
            .into_iter()
            .flatten()
            .find(|post| post.ts == timestamp && post.ts <= clock);
        let Some(post) = post else {
            return Ok(Vec::new());
        };
        let mut found = Vec::with_capacity(post.replies.len() + 1);
        found.push(post.message(clock));
        for &reply in post.replies.iter().take_while(|&&reply| reply <= clock) {
            found.push(json!({"ts": slack_ts(reply), "thread_ts": thread_ts, "text": "reply"}));
        }
        Ok(found)
    }

    fn channel_info(&self, _channel: &str) -> Result<Value> {
        Ok(json!({"name": "general"}))
    }

    fn user_info(&self, _user: &str) -> Result<Option<Value>> {
        Ok(None)
    }

    fn list_conversations(&self, _types: &str, _exclude_archived: bool) -> Result<Vec<Value>> {
        bail!("timeline fetches use explicit streams")
    }
}

pub(super) type RecordPair = (DateTime<Utc>, bool);

pub(super) struct Fetch {
    pub(super) name: String,
    pub(super) messages: Vec<Message>,
    pub(super) window_end: Vec<RecordPair>,
    pub(super) from_cursor: Vec<RecordPair>,
}

pub(super) fn catch_up_fetches(
    c: DateTime<Utc>,
    channel: &str,
    api: &Timeline,
    request: &mut FetchRequest,
    initial: &Fetch,
    expected: [(Vec<RecordPair>, Vec<RecordPair>); 7],
    name_prefix: &str,
) -> Result<Vec<Fetch>> {
    let mut catch_up: Vec<Fetch> = Vec::with_capacity(expected.len());
    for (step, (window_end, from_cursor)) in (0_i64..).zip(expected) {
        let previous = catch_up.last().unwrap_or(initial);
        request.cursors.insert(
            channel.to_owned(),
            stream_cursor(&previous.messages, channel)
                .context("the preceding fetch returns a cursor")?,
        );
        request.window_end = c + Duration::days(45) + Duration::minutes(15 * step);
        // Slack answers at this fetch's window end, not at the end of its seven-day slice.
        api.clock.set(request.window_end);
        catch_up.push(Fetch {
            name: format!("{name_prefix} {}", step + 1),
            messages: fetch_messages(request, api)?,
            window_end,
            from_cursor,
        });
    }
    Ok(catch_up)
}

/// Compares sorted multisets, keeping repeated records in the difference reports.
pub(super) fn record_differences(fetches: &[Fetch]) -> Vec<String> {
    let mut reports = Vec::new();
    for fetch in fetches {
        let mut actual: Vec<RecordPair> = fetch
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Record(record) => Some((record.ts, record.context)),
                _ => None,
            })
            .collect();
        actual.sort_unstable();
        let mut expected = Vec::with_capacity(fetch.window_end.len() + fetch.from_cursor.len());
        expected.extend_from_slice(&fetch.window_end);
        expected.extend_from_slice(&fetch.from_cursor);
        expected.sort_unstable();
        let mut actual = actual.into_iter().peekable();
        let mut missing = Vec::new();
        let mut unexpected = Vec::new();
        for expected in expected {
            while actual.peek().is_some_and(|&record| record < expected) {
                unexpected.extend(actual.next());
            }
            if actual.peek() == Some(&expected) {
                let _ = actual.next();
            } else {
                missing.push(expected);
            }
        }
        unexpected.extend(actual);
        if !missing.is_empty() || !unexpected.is_empty() {
            let missing: Vec<_> = missing
                .into_iter()
                .map(|(ts, context)| (slack_ts(ts), context))
                .collect();
            let unexpected: Vec<_> = unexpected
                .into_iter()
                .map(|(ts, context)| (slack_ts(ts), context))
                .collect();
            reports.push(format!(
                "{}: missing {missing:?}; unexpected {unexpected:?}",
                fetch.name
            ));
        }
    }
    reports
}

/// Counts records, not context parents, over the catch-up fetches supplied by the test.
pub(super) fn reply_occurrences(fetches: &[Fetch], named: &[(&str, DateTime<Utc>)]) -> Vec<String> {
    let mut reports = Vec::with_capacity(named.len());
    for &(name, timestamp) in named {
        let count = fetches
            .iter()
            .flat_map(|fetch| &fetch.messages)
            .filter(|message| match message {
                Message::Record(record) => record.ts == timestamp && !record.context,
                _ => false,
            })
            .count();
        if count != 1 {
            reports.push(format!(
                "{name} ({}): expected 1 reply record, got {count}",
                slack_ts(timestamp)
            ));
        }
    }
    reports
}

pub(super) fn cursor_differences(
    fetches: &[Fetch],
    channel: &str,
    expected: &[DateTime<Utc>],
) -> Vec<String> {
    let mut reports = Vec::new();
    if fetches.len() != expected.len() {
        reports.push(format!(
            "{channel}: {} fetches for {} expected cursors",
            fetches.len(),
            expected.len()
        ));
    }
    for (fetch, &expected) in fetches.iter().zip(expected) {
        let actual = stream_cursor(&fetch.messages, channel);
        let expected = expected.to_rfc3339_opts(SecondsFormat::Secs, true);
        if actual.as_deref() != Some(expected.as_str()) {
            reports.push(format!(
                "{}: {channel} cursor expected {expected}, got {actual:?}",
                fetch.name
            ));
        }
    }
    reports
}
