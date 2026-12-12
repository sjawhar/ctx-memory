//! Catch-up fetches after holds that leave their cursors unchanged.

use super::fixtures::*;
use super::timeline::{
    cursor_differences, record_differences, reply_occurrences, Fetch, Post, Timeline,
};

#[test]
fn a_four_day_hold_loses_no_reply() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let root = scratch("four-day-hold")?;
    let channel = "C0EXAMPLE01";
    let m = c - Duration::hours(24);
    let r1 = c + Duration::hours(12);
    let r2 = c + Duration::days(3);
    let api = Timeline::new(
        c,
        BTreeMap::from([(
            channel.to_owned(),
            vec![Post {
                ts: m,
                replies: vec![r1, r2],
            }],
        )]),
    );
    let mut request = fetch_request(&root, c, vec![channel.to_owned()], Vec::new());
    request.backfill_hours = 96;
    api.clock.set(request.window_end);
    let initial = Fetch {
        name: "before hold".to_owned(),
        messages: fetch_messages(&request, &api)?,
        window_end: vec![(m, false)],
        from_cursor: Vec::new(),
    };
    request.cursors.insert(
        channel.to_owned(),
        stream_cursor(&initial.messages, channel).context("the pre-hold fetch returns a cursor")?,
    );
    request.window_end = c + Duration::days(4);
    api.clock.set(request.window_end);
    let catch_up = [Fetch {
        name: "catch-up 1".to_owned(),
        messages: fetch_messages(&request, &api)?,
        window_end: Vec::new(),
        from_cursor: vec![(m, true), (r1, false), (r2, false)],
    }];
    std::fs::remove_dir_all(&root)?;

    let mut reports = record_differences(std::slice::from_ref(&initial));
    reports.extend(record_differences(&catch_up));
    reports.extend(reply_occurrences(&catch_up, &[("R1", r1), ("R2", r2)]));
    reports.extend(cursor_differences(
        std::slice::from_ref(&initial),
        channel,
        &[c],
    ));
    reports.extend(cursor_differences(
        &catch_up,
        channel,
        &[request.window_end],
    ));
    assert!(reports.is_empty(), "{}", reports.join("\n"));
    Ok(())
}

#[test]
fn a_forty_five_day_hold_loses_no_reply() -> Result<()> {
    let c = at("2026-10-01T00:00:00Z")?;
    let root = scratch("forty-five-day-hold")?;
    let channel = "C0EXAMPLE01";
    let p = c - Duration::days(3);
    let p1 = c - Duration::days(1);
    let r3 = c + Duration::days(40);
    let u = c + Duration::days(1);
    let u1 = c + Duration::days(2);
    let u2 = c + Duration::days(5);
    let u3 = c + Duration::days(10);
    let x = c + Duration::days(6) + Duration::hours(23);
    let x1 = c + Duration::days(7) + Duration::hours(1);
    let unanswered = c + Duration::days(20);
    let api = long_hold_timeline(c, channel);
    let mut request = fetch_request(&root, c, vec![channel.to_owned()], Vec::new());
    request.backfill_hours = 96;
    api.clock.set(request.window_end);
    let initial = Fetch {
        name: "before hold".to_owned(),
        messages: fetch_messages(&request, &api)?,
        window_end: vec![(p, false), (p1, false)],
        from_cursor: Vec::new(),
    };
    let expected = [
        (vec![(u, false), (x, false)], vec![(u1, false), (u2, false)]),
        (
            Vec::new(),
            vec![(u, true), (u3, false), (x, true), (x1, false)],
        ),
        (vec![(unanswered, false)], Vec::new()),
        (Vec::new(), Vec::new()),
        (Vec::new(), Vec::new()),
        (Vec::new(), vec![(p, true), (r3, false)]),
        (Vec::new(), Vec::new()),
    ];
    let mut catch_up: Vec<Fetch> = Vec::with_capacity(expected.len());
    for (step, (window_end, from_cursor)) in (0_i64..).zip(expected) {
        let previous = catch_up.last().unwrap_or(&initial);
        request.cursors.insert(
            channel.to_owned(),
            stream_cursor(&previous.messages, channel)
                .context("the preceding fetch returns a cursor")?,
        );
        request.window_end = c + Duration::days(45) + Duration::minutes(15 * step);
        // Slack answers at this fetch's window end, not at the end of its seven-day slice.
        api.clock.set(request.window_end);
        catch_up.push(Fetch {
            name: format!("catch-up {}", step + 1),
            messages: fetch_messages(&request, &api)?,
            window_end,
            from_cursor,
        });
    }
    std::fs::remove_dir_all(&root)?;

    let mut reports = record_differences(std::slice::from_ref(&initial));
    reports.extend(record_differences(&catch_up));
    reports.extend(reply_occurrences(
        &catch_up,
        &[("R3", r3), ("U1", u1), ("U2", u2), ("U3", u3), ("X1", x1)],
    ));
    reports.extend(cursor_differences(
        std::slice::from_ref(&initial),
        channel,
        &[c],
    ));
    let expected_cursors = [
        c + Duration::days(7),
        c + Duration::days(14),
        c + Duration::days(21),
        c + Duration::days(28),
        c + Duration::days(35),
        c + Duration::days(42),
        c + Duration::days(45) + Duration::minutes(90),
    ];
    reports.extend(cursor_differences(&catch_up, channel, &expected_cursors));
    reports.extend(isolated_thread_reports(c, channel, &expected_cursors)?);
    assert!(reports.is_empty(), "{}", reports.join("\n"));
    Ok(())
}

/// The 45-day hold of U's thread alone, on its own state: no older followed thread reads the
/// history back past U. The first catch-up finds the thread and saves it in the index. The
/// second's initial history read starts 48 hours before its cursor, after U was posted. Only
/// U's retained index entry makes read-back reach U and read U3.
fn isolated_thread_reports(
    c: DateTime<Utc>,
    channel: &str,
    expected_cursors: &[DateTime<Utc>],
) -> Result<Vec<String>> {
    let root = scratch("forty-five-day-hold-isolated")?;
    let u = c + Duration::days(1);
    let u1 = c + Duration::days(2);
    let u2 = c + Duration::days(5);
    let u3 = c + Duration::days(10);
    let api = Timeline::new(
        c,
        BTreeMap::from([(
            channel.to_owned(),
            vec![Post {
                ts: u,
                replies: vec![u1, u2, u3],
            }],
        )]),
    );
    let mut request = fetch_request(&root, c, vec![channel.to_owned()], Vec::new());
    request.backfill_hours = 96;
    api.clock.set(request.window_end);
    let initial = Fetch {
        name: "isolated before hold".to_owned(),
        messages: fetch_messages(&request, &api)?,
        window_end: Vec::new(),
        from_cursor: Vec::new(),
    };
    let expected = [
        (vec![(u, false)], vec![(u1, false), (u2, false)]),
        (Vec::new(), vec![(u, true), (u3, false)]),
        (Vec::new(), Vec::new()),
        (Vec::new(), Vec::new()),
        (Vec::new(), Vec::new()),
        (Vec::new(), Vec::new()),
        (Vec::new(), Vec::new()),
    ];
    let mut catch_up: Vec<Fetch> = Vec::with_capacity(expected.len());
    for (step, (window_end, from_cursor)) in (0_i64..).zip(expected) {
        let previous = catch_up.last().unwrap_or(&initial);
        request.cursors.insert(
            channel.to_owned(),
            stream_cursor(&previous.messages, channel)
                .context("the preceding fetch returns a cursor")?,
        );
        request.window_end = c + Duration::days(45) + Duration::minutes(15 * step);
        api.clock.set(request.window_end);
        catch_up.push(Fetch {
            name: format!("isolated catch-up {}", step + 1),
            messages: fetch_messages(&request, &api)?,
            window_end,
            from_cursor,
        });
    }
    std::fs::remove_dir_all(&root)?;

    let mut reports = record_differences(std::slice::from_ref(&initial));
    reports.extend(record_differences(&catch_up));
    reports.extend(reply_occurrences(
        &catch_up,
        &[("U1", u1), ("U2", u2), ("U3", u3)],
    ));
    reports.extend(cursor_differences(
        std::slice::from_ref(&initial),
        channel,
        &[c],
    ));
    reports.extend(cursor_differences(&catch_up, channel, expected_cursors));
    Ok(reports)
}

fn long_hold_timeline(c: DateTime<Utc>, channel: &str) -> Timeline {
    Timeline::new(
        c,
        BTreeMap::from([(
            channel.to_owned(),
            vec![
                Post {
                    ts: c - Duration::days(3),
                    replies: vec![c - Duration::days(1), c + Duration::days(40)],
                },
                Post {
                    ts: c + Duration::days(1),
                    replies: vec![
                        c + Duration::days(2),
                        c + Duration::days(5),
                        c + Duration::days(10),
                    ],
                },
                Post {
                    ts: c + Duration::days(6) + Duration::hours(23),
                    replies: vec![c + Duration::days(7) + Duration::hours(1)],
                },
                Post {
                    ts: c + Duration::days(20),
                    replies: Vec::new(),
                },
            ],
        )]),
    )
}
