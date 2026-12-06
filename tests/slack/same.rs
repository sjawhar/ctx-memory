//! No-hold windows preserve baseline records and add only the cursor-counted threads.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use crate::fixtures::{
    assert_absent, assert_once, assert_same_window, baseline, origin, pointer, Fixture, Window,
    CHANNEL, SECOND_CHANNEL,
};

type Expected = (&'static str, String, bool);

struct NoHold {
    fixture: Fixture,
    windows: Vec<Window>,
    expected: Vec<Vec<Expected>>,
    omitted: Vec<Vec<String>>,
    replies: Vec<String>,
    controls: Vec<String>,
    poll_days: u32,
}

fn followed_threads(fixture: &Fixture, cursor: DateTime<Utc>) -> Result<(String, String)> {
    let s = fixture
        .slack
        .text(CHANNEL, cursor - Duration::days(40), "S")?;
    let l = fixture.slack.reply(
        CHANNEL,
        &s,
        cursor - Duration::days(30) + Duration::minutes(5),
        "L",
    )?;
    let s2 = fixture
        .slack
        .text(CHANNEL, cursor - Duration::days(41), "S2")?;
    let l2 = fixture.slack.reply(
        CHANNEL,
        &s2,
        cursor - Duration::days(30) - Duration::hours(1),
        "L2",
    )?;
    fixture.seed_threads(&BTreeMap::from([(s.clone(), l), (s2.clone(), l2)]))?;
    Ok((s, s2))
}

fn newly_listed_channel(
    fixture: &Fixture,
    cursor: DateTime<Utc>,
) -> Result<(Vec<Expected>, Expected)> {
    let end = cursor + Duration::minutes(15);
    fixture.slack.channel(
        SECOND_CHANNEL,
        "new-channel",
        Some(cursor + Duration::minutes(5)),
    )?;
    let plain = fixture.slack.text(
        SECOND_CHANNEL,
        end - Duration::hours(1),
        "new-channel plain",
    )?;
    let parent = fixture.slack.text(
        SECOND_CHANNEL,
        end - Duration::hours(30),
        "new-channel parent",
    )?;
    let reply = fixture.slack.reply(
        SECOND_CHANNEL,
        &parent,
        end - Duration::hours(2),
        "new-channel reply",
    )?;
    let next = fixture.slack.text(
        SECOND_CHANNEL,
        cursor + Duration::minutes(25),
        "new-channel next window",
    )?;
    Ok((
        vec![
            (SECOND_CHANNEL, plain, false),
            (SECOND_CHANNEL, parent, true),
            (SECOND_CHANNEL, reply, false),
        ],
        (SECOND_CHANNEL, next, false),
    ))
}

fn thirty_days(binary: &Path) -> Result<NoHold> {
    let fixture = Fixture::new("slack-no-hold-thirty-days", binary, 24, 30)?;
    let cursor = origin()?;
    let end = cursor + Duration::minutes(15);
    let (s, s2) = followed_threads(&fixture, cursor)?;
    let text = |offset: Duration, text: &str| fixture.slack.text(CHANNEL, cursor + offset, text);
    let reply = |parent: &str, offset: Duration, text: &str| {
        fixture.slack.reply(CHANNEL, parent, cursor + offset, text)
    };
    let plain0 = text(-Duration::hours(1), "plain before C")?;
    let plain1 = text(Duration::minutes(11), "plain before W")?;
    let plain2 = text(Duration::minutes(26), "plain before W2")?;
    let common = text(-Duration::hours(2), "common parent")?;
    let common_reply = reply(&common, Duration::minutes(3), "common reply")?;
    let b = text(-Duration::hours(48) + Duration::minutes(5), "B")?;
    let br = reply(&b, Duration::minutes(5), "BR")?;
    let br2 = reply(&b, Duration::minutes(12), "BR2")?;
    let br3 = reply(&b, Duration::minutes(20), "BR3")?;
    let sr = reply(&s, Duration::minutes(10), "SR")?;
    let sr2 = reply(&s, Duration::minutes(22), "SR2")?;
    let old = text(-Duration::hours(49), "outside first-reply horizon")?;
    let old_reply = reply(
        &old,
        Duration::minutes(7),
        "outside first-reply horizon reply",
    )?;
    let ss = reply(&s2, Duration::minutes(8), "SS")?;
    let (new_second, new_third) = newly_listed_channel(&fixture, cursor)?;

    let mut windows = Vec::new();
    for at in [cursor, end, cursor + Duration::minutes(30)] {
        let window = fixture.fetch(at)?;
        fixture.assert_cursor(CHANNEL, at, &window)?;
        if at != cursor {
            fixture.assert_cursor(SECOND_CHANNEL, at, &window)?;
        }
        windows.push(window);
    }
    let omitted = vec![
        Vec::new(),
        [&b, &s, &br, &br2, &sr]
            .into_iter()
            .map(|ts| pointer(CHANNEL, ts))
            .collect(),
        [&b, &s, &br3, &sr2]
            .into_iter()
            .map(|ts| pointer(CHANNEL, ts))
            .collect(),
    ];
    let mut second = vec![
        (CHANNEL, plain1, false),
        (CHANNEL, common.clone(), true),
        (CHANNEL, common_reply, false),
        (CHANNEL, b.clone(), true),
        (CHANNEL, s.clone(), true),
        (CHANNEL, br.clone(), false),
        (CHANNEL, br2.clone(), false),
        (CHANNEL, sr.clone(), false),
    ];
    second.extend(new_second);
    let expected = vec![
        vec![(CHANNEL, plain0, false), (CHANNEL, common, false)],
        second,
        vec![
            (CHANNEL, plain2, false),
            (CHANNEL, b, true),
            (CHANNEL, s, true),
            (CHANNEL, br3.clone(), false),
            (CHANNEL, sr2.clone(), false),
            new_third,
        ],
    ];
    fixture.assert_isolated()?;
    Ok(NoHold {
        fixture,
        windows,
        expected,
        omitted,
        replies: vec![br, br2, br3, sr, sr2],
        controls: vec![old, old_reply, ss],
        poll_days: 30,
    })
}

fn one_day(binary: &Path) -> Result<NoHold> {
    let fixture = Fixture::new("slack-no-hold-one-day", binary, 24, 1)?;
    let cursor = origin()?;
    let b1 = fixture.slack.text(
        CHANNEL,
        cursor - Duration::days(1) + Duration::minutes(5),
        "B1",
    )?;
    let reply = fixture
        .slack
        .reply(CHANNEL, &b1, cursor + Duration::minutes(5), "B1 reply")?;
    let plain = fixture.slack.text(
        CHANNEL,
        cursor + Duration::minutes(10),
        "one-day common plain",
    )?;
    let control = fixture.slack.text(
        CHANNEL,
        cursor - Duration::days(1) - Duration::hours(1),
        "one-day control",
    )?;
    let control_reply = fixture.slack.reply(
        CHANNEL,
        &control,
        cursor + Duration::minutes(7),
        "one-day control reply",
    )?;
    let mut windows = Vec::new();
    for at in [cursor, cursor + Duration::minutes(15)] {
        let window = fixture.fetch(at)?;
        fixture.assert_cursor(CHANNEL, at, &window)?;
        windows.push(window);
    }
    let omitted = vec![
        Vec::new(),
        vec![pointer(CHANNEL, &b1), pointer(CHANNEL, &reply)],
    ];
    let expected = vec![
        vec![(CHANNEL, b1.clone(), false)],
        vec![
            (CHANNEL, b1, true),
            (CHANNEL, reply.clone(), false),
            (CHANNEL, plain, false),
        ],
    ];
    fixture.assert_isolated()?;
    Ok(NoHold {
        fixture,
        windows,
        expected,
        omitted,
        replies: vec![reply],
        controls: vec![control, control_reply],
        poll_days: 1,
    })
}

fn assert_controls(run: &NoHold) {
    for control in &run.controls {
        assert_absent(&run.windows, CHANNEL, control);
    }
}

fn assert_head(run: &NoHold) -> Result<()> {
    assert_eq!(run.windows.len(), run.expected.len());
    for (window, expected) in run.windows.iter().zip(&run.expected) {
        assert_eq!(
            window.records.len(),
            expected.len(),
            "every record in {} is accounted for",
            window.id
        );
        for (channel, ts, context) in expected {
            window.assert_message(channel, ts, *context);
        }
    }
    for reply in &run.replies {
        assert_once(&run.windows, CHANNEL, reply);
    }
    assert_controls(run);
    let cursor = origin()?;
    let first = run.windows.first().context("fetch 1")?;
    let second = run.windows.get(1).context("fetch 2")?;
    let read_back = Duration::days(i64::from(run.poll_days.min(2)));
    first.assert_history(CHANNEL, cursor - read_back, cursor);
    second.assert_history(CHANNEL, cursor - read_back, cursor + Duration::minutes(15));
    if run.poll_days == 30 {
        let streams = first
            .manifest
            .pointer("/sources/slack/streams")
            .and_then(Value::as_object)
            .context("the first fetch's Slack stream manifests")?;
        assert!(streams.get(SECOND_CHANNEL).is_none_or(Value::is_null));
        assert_eq!(
            first.calls("conversations.history", SECOND_CHANNEL),
            Vec::<BTreeMap<String, String>>::new()
        );
        let end = cursor + Duration::minutes(15);
        second.assert_history(SECOND_CHANNEL, end - Duration::hours(48), end);
        let third = run.windows.get(2).context("fetch 3")?;
        third.assert_history(
            CHANNEL,
            end - Duration::hours(48),
            cursor + Duration::minutes(30),
        );
    }
    run.fixture.assert_isolated()
}

#[test]
fn with_no_hold_a_fetch_reads_v0_3_13s_records_and_the_replies_counted_from_the_cursor(
) -> Result<()> {
    let run = thirty_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    assert_head(&run)
}

#[test]
fn with_a_one_day_thread_poll_the_first_replies_are_counted_one_day_from_the_cursor() -> Result<()>
{
    let run = one_day(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    assert_head(&run)
}

fn assert_baseline(head: &NoHold, baseline: &NoHold) -> Result<()> {
    assert_head(head)?;
    assert_controls(baseline);
    for reply in &baseline.replies {
        assert_absent(&baseline.windows, CHANNEL, reply);
    }
    assert_eq!(head.windows.len(), baseline.windows.len());
    for (index, ((head_window, baseline_window), omitted)) in head
        .windows
        .iter()
        .zip(&baseline.windows)
        .zip(&head.omitted)
        .enumerate()
    {
        let warning = (head.poll_days == 30 && index > 0).then_some((
            "source slack: 1 tracked thread(s) idle over 30 days not polled",
            "source slack: 2 tracked thread(s) idle over 30 days not polled",
        ));
        assert_same_window(head_window, baseline_window, omitted, warning)?;
    }
    if head.poll_days == 30 {
        let head = head.windows.get(1).context("head fetch 2")?;
        let baseline = baseline.windows.get(1).context("baseline fetch 2")?;
        assert_eq!(
            head.calls("conversations.history", SECOND_CHANNEL),
            baseline.calls("conversations.history", SECOND_CHANNEL),
            "a stream with no cursor sends the same history request"
        );
    }
    baseline.fixture.assert_isolated()
}

#[test]
#[ignore = "needs CTX_TEST_BASELINE_CTX, a ctx built from legion/INFRA-8167-baseline"]
fn the_baseline_writes_the_same_records_but_the_replies_counted_from_the_cursor() -> Result<()> {
    let baseline = baseline()?;
    let head_thirty = thirty_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    let baseline_thirty = thirty_days(&baseline)?;
    assert_baseline(&head_thirty, &baseline_thirty)?;
    let head_one = one_day(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    let baseline_one = one_day(&baseline)?;
    assert_baseline(&head_one, &baseline_one)
}
