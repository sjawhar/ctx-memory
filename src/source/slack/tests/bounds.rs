//! How far a cursor's read-back reads: as far as the widest run of the page-counted read-back of
//! 57a02948 under a page fill Slack permits, and no further.

use super::fixtures::*;
use super::pagination::{
    ended_ok, fetch_once, index_following, record_at, rows_below_first_reply_horizon, Fetched,
    CHANNEL,
};
use super::replies::{slack_as_of, Generated};

/// One full-page fetch from cursor C to C+15m over `threads`, whose index follows `followed`,
/// each last answered a day before C.
fn fetch_from_c(threads: &[Generated], followed: &[DateTime<Utc>]) -> Result<Fetched> {
    let c = at("2026-10-01T00:00:00Z")?;
    let end = c + Duration::minutes(15);
    let latest = c - Duration::days(1);
    let activity: Vec<_> = followed.iter().map(|parent| (*parent, latest)).collect();
    let root = scratch("read-back-bound")?;
    write_index(&root, &index_following(&activity)?)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let fetched = fetch_once(&root, threads, None, &mut cursor, end, end)?;
    std::fs::remove_dir_all(root)?;
    Ok(fetched)
}

fn sorted(mut records: Vec<(String, bool)>) -> Vec<(String, bool)> {
    records.sort_unstable();
    records
}

#[test]
fn a_full_page_read_stops_at_the_unreached_threads_comparator_bound() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let parent = e - Duration::seconds(2_001);
    let latest = c - Duration::days(1);
    let answered = [(1_500, c + Duration::minutes(5)), (2_001, latest)];
    let normal = c + Duration::minutes(2);
    let threads = rows_below_first_reply_horizon(c, normal, 2_001, &answered);
    let fetched = fetch_from_c(&threads, &[parent])?;

    // With one followed parent, every comparator run stops after its first page.
    assert_eq!(fetched.records, vec![record_at(normal, false)]);
    assert_eq!(fetched.history_pages, 2);
    assert_eq!(
        fetched.reply_calls,
        vec![(CHANNEL.to_owned(), slack_ts(parent))]
    );
    Ok(())
}

#[test]
fn a_read_back_reaches_the_widest_comparator_row_and_no_further() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let q_reply = c + Duration::minutes(5);
    let normal = c + Duration::minutes(2);
    let followed = [e - Duration::seconds(500), e - Duration::seconds(2_000)];
    // A 499-message first page leaves both parents ahead, and a 999-message second page ends at
    // row 1,498: no permitted fill reaches row 1,499.
    for (q_row, read) in [(1_498, true), (1_499, false)] {
        let answered = [(500, latest), (q_row, q_reply), (2_000, latest)];
        let threads = rows_below_first_reply_horizon(c, normal, 2_000, &answered);
        let mut expected = vec![record_at(normal, false)];
        if read {
            expected.push(record_at(e - Duration::seconds(q_row), true));
            expected.push(record_at(q_reply, false));
        }
        assert_eq!(
            sorted(fetch_from_c(&threads, &followed)?.records),
            sorted(expected),
            "Q at row {q_row}",
        );
    }
    Ok(())
}

#[test]
fn found_parents_extend_the_read_back_to_their_widest_row() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let probe_reply = c + Duration::minutes(5);
    let normal = c + Duration::minutes(2);
    // Only B, at row 2,000, is followed. A at row 500 and Q at row 1,400 were answered within the
    // thread horizon, so each counts once examined: rows 500, 1,400 and 2,000 reach row 1,998.
    for (probe_row, read) in [(1_998, true), (1_999, false)] {
        let answered = [
            (500, latest),
            (1_400, latest),
            (probe_row, probe_reply),
            (2_000, latest),
        ];
        let threads = rows_below_first_reply_horizon(c, normal, 2_000, &answered);
        let mut expected = vec![record_at(normal, false)];
        if read {
            expected.push(record_at(e - Duration::seconds(probe_row), true));
            expected.push(record_at(probe_reply, false));
        }
        assert_eq!(
            sorted(fetch_from_c(&threads, &[e - Duration::seconds(2_000)])?.records),
            sorted(expected),
            "probe at row {probe_row}",
        );
    }
    Ok(())
}

#[test]
fn fifty_followed_parents_on_one_page_extend_the_read_back_by_their_widest_run() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let normal = c + Duration::minutes(2);
    let mut answered: Vec<_> = (1..=50).map(|row| (row, latest)).collect();
    answered.push((3_000, latest));
    let threads = rows_below_first_reply_horizon(c, normal, 3_000, &answered);
    let followed: Vec<_> = answered
        .iter()
        .map(|(row, _)| e - Duration::seconds(*row))
        .collect();
    let fetched = fetch_from_c(&threads, &followed)?;

    // A first page of 49 messages leaves the 50th parent and the deep one ahead, so a full
    // second page reaches row 1,048: two read-back pages, where full pages alone read one.
    assert_eq!(fetched.records, vec![record_at(normal, false)]);
    assert_eq!(fetched.history_pages, 3);
    assert_eq!(
        fetched.reply_calls,
        vec![(CHANNEL.to_owned(), slack_ts(e - Duration::seconds(3_000)))]
    );
    Ok(())
}

#[test]
fn a_read_back_never_reads_below_its_deepest_followed_parent() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let normal = c + Duration::minutes(2);
    let answered = [
        (100, c - Duration::days(1)),
        (101, c + Duration::minutes(5)),
    ];
    let threads = rows_below_first_reply_horizon(c, normal, 101, &answered);
    let fetched = fetch_from_c(&threads, &[e - Duration::seconds(100)])?;

    assert_eq!(fetched.records, vec![record_at(normal, false)]);
    assert_eq!(fetched.history_pages, 2);
    assert_eq!(fetched.reply_calls, Vec::<(String, String)>::new());
    Ok(())
}

#[test]
fn a_busy_required_window_leaves_the_read_back_its_whole_reach() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let latest = c - Duration::days(1);
    let q_reply = c + Duration::minutes(5);
    let normal = c + Duration::minutes(2);
    let answered = [(500, q_reply), (2_000, latest)];
    let mut threads = rows_below_first_reply_horizon(c, normal, 2_000, &answered);
    for minute in 1..=2_000 {
        threads.push(Generated {
            parent: e + Duration::minutes(minute),
            replies: Vec::new(),
        });
    }
    let fetched = fetch_from_c(&threads, &[e - Duration::seconds(2_000)])?;

    assert_eq!(
        sorted(fetched.records),
        sorted(vec![
            record_at(normal, false),
            record_at(e - Duration::seconds(500), true),
            record_at(q_reply, false),
        ])
    );
    Ok(())
}

#[test]
fn a_no_cursor_read_keeps_the_short_page_busy_channel_behavior() -> Result<()> {
    let end = at("2026-10-01T00:00:00Z")?;
    let e = end - Duration::hours(48);
    let parent = e - Duration::seconds(201);
    let latest = end - Duration::days(1);
    let normal = end - Duration::minutes(10);
    let answered = [(150, end - Duration::minutes(5)), (201, latest)];
    let threads = rows_below_first_reply_horizon(end, normal, 201, &answered);
    let root = scratch("no-cursor-short-page-bound")?;
    write_index(&root, &index_following(&[(parent, latest)])?)?;
    let api = slack_as_of(&threads, end, PageSize(10));
    let request = fetch_request(&root, end, vec![CHANNEL.to_owned()], Vec::new());
    let messages = fetch_messages(&request, &api)?;
    std::fs::remove_dir_all(root)?;

    assert_eq!(
        ended_ok(&messages)?,
        end.to_rfc3339_opts(SecondsFormat::Secs, true)
    );
    assert_eq!(
        records(&messages)
            .into_iter()
            .map(|record| (record.pointer.clone(), record.context))
            .collect::<Vec<_>>(),
        vec![record_at(normal, false)],
    );
    assert_eq!(api.history_pages.get(), 2);
    assert_eq!(
        *api.reply_calls.borrow(),
        vec![(CHANNEL.to_owned(), slack_ts(parent))],
    );
    Ok(())
}
