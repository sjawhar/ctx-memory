//! Record preservation across request-dependent history pages.

use super::fixtures::*;
use super::pagination::{assert_held_keeps, fetch_once, record_at, CHANNEL};
use super::replies::Generated;

/// The page sizes of each history request by its `latest`.
fn plan(requests: &[(DateTime<Utc>, &[usize])]) -> BTreeMap<DateTime<Utc>, Vec<PageSize>> {
    requests
        .iter()
        .map(|(latest, sizes)| (*latest, sizes.iter().copied().map(PageSize).collect()))
        .collect()
}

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

/// One fetch from cursor C to C+15m over `short_page_fixture`, whose one history request gets
/// pages of `sizes`. Whatever the pages, the read reaches the thread horizon: it delivers every
/// one of the 1,501 messages.
fn window_end_records(sizes: &[usize]) -> Result<Vec<(String, bool)>> {
    let c = at("2026-10-01T00:00:00Z")?;
    let end = c + Duration::minutes(15);
    let planned = plan(&[(end, sizes)]);
    let (threads, index) = short_page_fixture(c, c + Duration::minutes(5))?;
    let root = scratch("packing-window-end")?;
    write_index(&root, &index)?;
    let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let fetched = fetch_once(&root, &threads, Some(&planned), &mut cursor, end, end)?;
    std::fs::remove_dir_all(&root)?;
    assert_eq!(
        fetched
            .delivered_pages
            .iter()
            .map(|(_, delivered)| delivered)
            .sum::<usize>(),
        1_501,
        "the fetch read short of the thread horizon: {:?}",
        fetched.delivered_pages,
    );
    let mut actual = fetched.records;
    actual.sort_unstable();
    Ok(actual)
}

fn expected_window_end_records() -> Result<Vec<(String, bool)>> {
    let c = at("2026-10-01T00:00:00Z")?;
    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(c - Duration::hours(48) - Duration::seconds(500), true),
        record_at(c + Duration::minutes(5), false),
    ];
    expected.sort_unstable();
    Ok(expected)
}

#[test]
fn a_request_dependent_page_fill_preserves_the_window_end_records() -> Result<()> {
    assert_eq!(window_end_records(&[10])?, expected_window_end_records()?);
    Ok(())
}

#[test]
fn an_empty_history_page_midway_preserves_the_window_end_records() -> Result<()> {
    assert_eq!(
        window_end_records(&[400, 0, 999])?,
        expected_window_end_records()?
    );
    Ok(())
}

#[test]
fn a_hold_under_request_dependent_page_fills_reads_every_no_hold_reply() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let q_reply = c + Duration::minutes(20);
    let first = c + Duration::minutes(15);
    let second = c + Duration::minutes(30);
    let resumed = c + Duration::days(4);
    let after = resumed + Duration::minutes(15);
    // The held catch-up gets ten-message pages; every other read gets full pages.
    let planned = plan(&[
        (first, &[999]),
        (second, &[999]),
        (resumed, &[10]),
        (after, &[999]),
    ]);
    let (threads, index) = short_page_fixture(c, q_reply)?;
    let no_hold_root = scratch("packing-no-hold")?;
    let held_root = scratch("packing-held")?;
    write_index(&no_hold_root, &index)?;
    write_index(&held_root, &index)?;
    let planned = Some(&planned);
    let mut no_hold_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut no_hold = fetch_once(
        &no_hold_root,
        &threads,
        planned,
        &mut no_hold_cursor,
        first,
        first,
    )?
    .records;
    let later = fetch_once(
        &no_hold_root,
        &threads,
        planned,
        &mut no_hold_cursor,
        second,
        second,
    )?;
    assert_eq!(
        later.delivered_pages.first(),
        Some(&(second, 999)),
        "the later no-hold read gets full pages: {:?}",
        later.delivered_pages,
    );
    no_hold.extend(later.records);
    for end in [resumed, after] {
        let fetched = fetch_once(
            &no_hold_root,
            &threads,
            planned,
            &mut no_hold_cursor,
            end,
            end,
        )?;
        no_hold.extend(fetched.records);
    }
    let mut held_cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
    let catch_up = fetch_once(
        &held_root,
        &threads,
        planned,
        &mut held_cursor,
        resumed,
        resumed,
    )?;
    assert!(
        catch_up.delivered_pages.contains(&(resumed, 10)),
        "the held read gets short pages: {:?}",
        catch_up.delivered_pages,
    );
    let post_hold = fetch_once(
        &held_root,
        &threads,
        planned,
        &mut held_cursor,
        after,
        after,
    )?;
    std::fs::remove_dir_all(&no_hold_root)?;
    std::fs::remove_dir_all(&held_root)?;

    assert!(
        post_hold.records.is_empty(),
        "a fetch after the advanced held cursor emitted old records: {:?}",
        post_hold.records,
    );
    let mut expected = vec![
        record_at(c + Duration::minutes(2), false),
        record_at(e - Duration::seconds(500), true),
        record_at(q_reply, false),
    ];
    no_hold.sort_unstable();
    expected.sort_unstable();
    assert_eq!(no_hold, expected, "the no-hold baseline must be complete");
    assert_held_keeps(&no_hold, &catch_up.records, c, c + Duration::minutes(2))
}

/// A busy channel of 5,500 messages over the thread horizon: the reply to Q, on the fourth page
/// of 999, is stored with Q as context, whichever followed threads lie on the pages above it.
#[test]
fn a_reply_to_a_message_four_pages_back_is_stored() -> Result<()> {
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
    // Followed blocks end each of the first three pages read back from E, and Q is on the
    // fourth; the 1,004 posts above E shift each block on its page.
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
    let mut actual =
        fetch_once(&root, &threads, None, &mut cursor, window_end, window_end)?.records;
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

/// A short first page of the history read hides no reply on the full pages after it.
#[test]
fn a_short_first_history_page_hides_no_reply_on_full_pages() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let e = c - Duration::hours(48);
    let end = c + Duration::minutes(15);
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
    for (name, first_page) in [("499-first-page", 499), ("full-pages", 999)] {
        let planned = plan(&[(end, &[first_page, 999])]);
        let root = scratch("packing-first-page-witness")?;
        write_index(&root, &index)?;
        let mut cursor = c.to_rfc3339_opts(SecondsFormat::Secs, true);
        let fetched = fetch_once(&root, &threads, Some(&planned), &mut cursor, end, end)?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(
            fetched.delivered_pages.first(),
            Some(&(end, first_page)),
            "{name}",
        );
        let mut actual = fetched.records;
        actual.sort_unstable();
        eprintln!("{name}: actual={actual:?}, expected={expected:?}");
        assert_eq!(actual, expected, "{name} loses Q's parent context or reply");
    }
    Ok(())
}
