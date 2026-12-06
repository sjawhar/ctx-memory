//! A four-day hold and seven catch-up slices after a forty-five-day hold lose no reply.

use std::path::Path;

use anyhow::{Context as _, Result};
use chrono::Duration;
use serde_json::Value;

use crate::fixtures::{
    assert_absent, assert_once, baseline, origin, pointer, Fixture, Window, CHANNEL,
};

struct Hold {
    fixture: Fixture,
    windows: Vec<Window>,
    parents: Vec<String>,
    replies: Vec<String>,
}

fn four_days(binary: &Path) -> Result<Hold> {
    let fixture = Fixture::new("slack-four-day-hold", binary, 96, 30)?;
    let cursor = origin()?;
    let parent = fixture
        .slack
        .text(CHANNEL, cursor - Duration::hours(24), "M")?;
    let r1 = fixture
        .slack
        .reply(CHANNEL, &parent, cursor + Duration::hours(12), "R1")?;
    let r2 = fixture
        .slack
        .reply(CHANNEL, &parent, cursor + Duration::days(3), "R2")?;
    let first = fixture.fetch(cursor)?;
    first.assert_message(CHANNEL, &parent, false);
    assert_absent(std::slice::from_ref(&first), CHANNEL, &r1);
    assert_absent(std::slice::from_ref(&first), CHANNEL, &r2);
    fixture.assert_cursor(CHANNEL, cursor, &first)?;
    let end = cursor + Duration::days(4);
    let catch_up = fixture.fetch(end)?;
    fixture.assert_cursor(CHANNEL, end, &catch_up)?;
    fixture.assert_isolated()?;
    Ok(Hold {
        fixture,
        windows: vec![first, catch_up],
        parents: vec![parent],
        replies: vec![r1, r2],
    })
}

fn forty_five_days(binary: &Path) -> Result<Hold> {
    let fixture = Fixture::new("slack-forty-five-day-hold", binary, 96, 30)?;
    let cursor = origin()?;
    let p = fixture
        .slack
        .text(CHANNEL, cursor - Duration::days(3), "P")?;
    let p1 = fixture
        .slack
        .reply(CHANNEL, &p, cursor - Duration::days(1), "P1")?;
    let r3 = fixture
        .slack
        .reply(CHANNEL, &p, cursor + Duration::days(40), "R3")?;
    let u = fixture
        .slack
        .text(CHANNEL, cursor + Duration::days(1), "U")?;
    let u1 = fixture
        .slack
        .reply(CHANNEL, &u, cursor + Duration::days(2), "U1")?;
    let u2 = fixture
        .slack
        .reply(CHANNEL, &u, cursor + Duration::days(10), "U2")?;
    let x = fixture.slack.text(
        CHANNEL,
        cursor + Duration::days(6) + Duration::hours(23),
        "X",
    )?;
    let x1 = fixture.slack.reply(
        CHANNEL,
        &x,
        cursor + Duration::days(7) + Duration::hours(1),
        "X1",
    )?;
    let q = fixture
        .slack
        .text(CHANNEL, cursor + Duration::days(20), "Q")?;
    let first = fixture.fetch(cursor)?;
    first.assert_message(CHANNEL, &p, false);
    first.assert_message(CHANNEL, &p1, false);
    assert_eq!(
        fixture
            .threads()?
            .get(CHANNEL)
            .and_then(|threads| threads.get(&p))
            .and_then(Value::as_str),
        Some(p1.as_str()),
        "a real fetch follows P before the hold"
    );
    fixture.assert_cursor(CHANNEL, cursor, &first)?;
    let mut windows = vec![first];
    for slice in 1..=7 {
        let end = cursor + Duration::days(45) + Duration::minutes(15 * (slice - 1));
        let window = fixture.fetch(end)?;
        let slice_end = if slice < 7 {
            cursor + Duration::days(7 * slice)
        } else {
            end
        };
        fixture.assert_cursor(CHANNEL, slice_end, &window)?;
        windows.push(window);
    }
    let third_slice = windows.get(3).context("the third catch-up slice")?;
    third_slice.assert_message(CHANNEL, &q, false);
    fixture.assert_isolated()?;
    Ok(Hold {
        fixture,
        windows,
        parents: vec![p, u, x],
        replies: vec![r3, u1, u2, x1],
    })
}

fn assert_four_days(run: &Hold) -> Result<()> {
    for reply in &run.replies {
        assert_once(&run.windows, CHANNEL, reply);
    }
    let catch_up = run.windows.get(1).context("the catch-up window")?;
    for parent in &run.parents {
        catch_up.assert_message(CHANNEL, parent, true);
    }
    run.fixture.assert_isolated()
}

fn assert_forty_five_days(run: &Hold) -> Result<()> {
    for reply in &run.replies {
        assert_once(&run.windows, CHANNEL, reply);
    }
    let p = run.parents.first().context("P")?;
    let u = run.parents.get(1).context("U")?;
    let x = run.parents.get(2).context("X")?;
    let r3 = run.replies.first().context("R3")?;
    let u1 = run.replies.get(1).context("U1")?;
    let u2 = run.replies.get(2).context("U2")?;
    let x1 = run.replies.get(3).context("X1")?;
    let first = run.windows.get(1).context("slice 1")?;
    first.assert_message(CHANNEL, u, false);
    first.assert_message(CHANNEL, u1, false);
    first.assert_message(CHANNEL, x, false);
    let second = run.windows.get(2).context("slice 2")?;
    second.assert_message(CHANNEL, u2, false);
    second.assert_message(CHANNEL, u, true);
    second.assert_message(CHANNEL, x1, false);
    second.assert_message(CHANNEL, x, true);
    let sixth = run.windows.get(6).context("slice 6")?;
    sixth.assert_message(CHANNEL, r3, false);
    sixth.assert_message(CHANNEL, p, true);
    run.fixture.assert_isolated()
}

#[test]
fn a_four_day_hold_loses_no_reply() -> Result<()> {
    let run = four_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    assert_four_days(&run)
}

#[test]
fn a_forty_five_day_hold_loses_no_reply() -> Result<()> {
    let run = forty_five_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    assert_forty_five_days(&run)
}

fn assert_baseline_records(head: &Hold, baseline: &Hold) {
    assert_eq!(head.windows.len(), baseline.windows.len());
    for reply in &baseline.replies {
        assert_absent(&baseline.windows, CHANNEL, reply);
    }
    let lost_replies: Vec<_> = head.replies.iter().map(|ts| pointer(CHANNEL, ts)).collect();
    let lost_parents: Vec<_> = head.parents.iter().map(|ts| pointer(CHANNEL, ts)).collect();
    for (head, baseline) in head.windows.iter().zip(&baseline.windows) {
        assert_eq!(head.id, baseline.id);
        let expected: Vec<_> = head
            .lines
            .iter()
            .zip(&head.records)
            .filter(|(_, held)| {
                !(lost_replies.contains(&held.record.pointer)
                    || held.record.context && lost_parents.contains(&held.record.pointer))
            })
            .map(|(line, _)| line)
            .collect();
        assert_eq!(
            expected,
            baseline.lines.iter().collect::<Vec<_>>(),
            "ordered records in {}",
            head.id
        );
    }
}

#[test]
#[ignore = "needs CTX_TEST_BASELINE_CTX, a ctx built from legion/INFRA-8167-baseline"]
fn the_baseline_loses_the_replies_of_each_hold() -> Result<()> {
    let baseline = baseline()?;
    let head_four = four_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    let baseline_four = four_days(&baseline)?;
    assert_four_days(&head_four)?;
    assert_baseline_records(&head_four, &baseline_four);
    let head_long = forty_five_days(Path::new(env!("CARGO_BIN_EXE_ctx")))?;
    let baseline_long = forty_five_days(&baseline)?;
    assert_forty_five_days(&head_long)?;
    assert_baseline_records(&head_long, &baseline_long);
    Ok(())
}
