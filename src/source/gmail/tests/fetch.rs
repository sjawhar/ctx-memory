//! The Gmail source's listings through Gmail's MCP tools, its cursor, its records and its
//! resolves.

use super::fixtures::*;

/// The search of a listing from `from` with the default query.
fn search(from: &str) -> Result<String> {
    Ok(format!(
        "search -category:promotions -category:social after:{}",
        seconds(from)?
    ))
}

/// Every cursor an earlier build wrote moves to the seen form on the first fetch, listing from an
/// hour before the time it names and losing no mail between: `<historyId>@<t>` (0.3.9's and
/// v0.4.22's cursor once a history walk or a listing reached the window end), the sliced
/// `<t>#<historyId>` and `<began>/<t>#<historyId>` (a catch-up, or a rewind of one), and a bare
/// time (a rewind's, and an earlier build's). The overlap's mail and the mail after `t` are read
/// and stored; mail older than the overlap, which the search can still list in a thread, is not
/// read. The new cursor names the window end and the mail of the hour before it.
#[test]
fn every_older_cursor_lists_from_an_hour_before_its_time() -> Result<()> {
    let older = message("00000000000000a1", "2026-10-25T10:30:00Z", "older")?;
    let overlap = message("00000000000000a2", "2026-10-25T11:30:00Z", "overlap")?;
    let between = message("00000000000000a3", "2026-10-25T15:00:00Z", "between")?;
    let late = message("00000000000000a4", "2026-10-25T17:30:00Z", "late")?;
    for cursor in [
        "13451822@2026-10-25T12:00:00Z",
        "2026-10-25T12:00:00Z#13451822",
        "2026-10-20T00:00:00Z/2026-10-25T12:00:00Z#13451822",
        "2026-10-25T12:00:00Z",
    ] {
        let api = FakeGmailApi::listing(&[
            older.clone(),
            overlap.clone(),
            between.clone(),
            late.clone(),
        ])?;
        let messages = run_fetch(&api, &fetch_request(Some(cursor))?)?;

        assert_eq!(
            pointers(&messages),
            [
                "gmail:00000000000000a2",
                "gmail:00000000000000a3",
                "gmail:00000000000000a4"
            ],
            "{cursor}"
        );
        assert_eq!(
            stream_end(&messages),
            Some((
                StreamStatus::Ok,
                Some("2026-10-25T18:00:00Z;00000000000000a4".to_owned())
            )),
            "{cursor}"
        );
        assert_eq!(stopped(&messages), Some(false), "{cursor}");
        assert_eq!(
            api.calls(),
            [
                search("2026-10-25T11:00:00Z")?,
                "message 00000000000000a2 PLAIN_TEXT".to_owned(),
                "message 00000000000000a3 PLAIN_TEXT".to_owned(),
                "message 00000000000000a4 PLAIN_TEXT".to_owned(),
            ],
            "{cursor}"
        );
    }
    Ok(())
}

/// A bare history ID, which an older build wrote, names no time to list from, and Gmail's MCP
/// tools keep no history to follow it: the stream stops before it calls Gmail, its cursor kept,
/// with the error that asks for an `[[ingest.rewind]]`.
#[test]
fn a_bare_history_id_stops_the_stream_until_a_rewind_names_a_time() -> Result<()> {
    let api = FakeGmailApi::listing(&[message(
        "00000000000000a1",
        "2026-10-25T17:30:00Z",
        "first",
    )?])?;
    let messages = run_fetch(&api, &fetch_request(Some("13451822"))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(stream_end(&messages), Some((StreamStatus::Error, None)));
    let error = stream_error(&messages).unwrap_or_default();
    assert!(
        error.contains("13451822") && error.contains("[[ingest.rewind]]"),
        "{error}"
    );
    assert_eq!(api.calls(), [] as [String; 0]);
    Ok(())
}

/// A fetch lists from an hour before its cursor's time, reads a message of that hour the cursor
/// does not name, and skips one it names without reading it. Its cursor names the messages
/// dated within the hour before the new window end, the one it skipped among them, and no longer
/// one dated before that hour.
#[test]
fn the_overlap_reads_a_new_message_and_skips_one_already_seen() -> Result<()> {
    let before = message("00000000000000b0", "2026-10-25T16:00:00Z", "before")?;
    let early = message("00000000000000b1", "2026-10-25T16:40:00Z", "early")?;
    let seen = message("00000000000000b2", "2026-10-25T17:10:00Z", "seen")?;
    let new = message("00000000000000b3", "2026-10-25T17:20:00Z", "new")?;
    let api = FakeGmailApi::listing(&[before, early, seen, new])?;
    let request = fetch_request(Some(
        "2026-10-25T17:30:00Z;00000000000000b1,00000000000000b2",
    ))?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(pointers(&messages), ["gmail:00000000000000b3"]);
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some("2026-10-25T18:00:00Z;00000000000000b2,00000000000000b3".to_owned())
        ))
    );
    assert_eq!(
        api.calls(),
        [
            search("2026-10-25T16:30:00Z")?,
            "message 00000000000000b3 PLAIN_TEXT".to_owned()
        ]
    );
    Ok(())
}

/// Gmail's search reads `after:<t>` as a second and also answers a message dated at second
/// `t - 1` (seen live on 2026-12-24: a message at 21:40:05Z came back for `after:…405` and
/// `after:…406`, not for `after:…407`). Such a message is older than the overlap, so the
/// fetch stores it no second time and reads none of it, whether or not the cursor still names
/// it; only the one new message of the hour is read.
#[test]
fn a_message_dated_a_second_before_the_search_cutoff_is_not_stored_again() -> Result<()> {
    let edge = message("00000000000000d1", "2026-10-25T16:29:59Z", "edge")?;
    let new = message("00000000000000d2", "2026-10-25T17:20:00Z", "new")?;
    for cursor in [
        "2026-10-25T17:30:00Z;00000000000000d1",
        "2026-10-25T17:30:00Z;",
    ] {
        let api = FakeGmailApi::listing(&[edge.clone(), new.clone()])?;
        let messages = run_fetch(&api, &fetch_request(Some(cursor))?)?;

        assert_eq!(pointers(&messages), ["gmail:00000000000000d2"], "{cursor}");
        assert_eq!(
            api.calls(),
            [
                search("2026-10-25T16:30:00Z")?,
                "message 00000000000000d2 PLAIN_TEXT".to_owned()
            ],
            "{cursor}"
        );
        assert_eq!(
            stream_end(&messages),
            Some((
                StreamStatus::Ok,
                Some("2026-10-25T18:00:00Z;00000000000000d2".to_owned())
            )),
            "{cursor}"
        );
    }
    Ok(())
}

/// A message that arrived after the window end, at a time a clock has reached, is not stored
/// and not seen, so the cursor does not name it; the next fetch, which lists from an hour before
/// this window's end, reads and stores it.
#[test]
fn a_message_after_the_window_end_is_held_for_the_next_fetch() -> Result<()> {
    let after = message("00000000000000c1", "2026-10-25T18:30:00Z", "after")?;
    let api = FakeGmailApi::listing(std::slice::from_ref(&after))?;
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    let Some((StreamStatus::Ok, Some(cursor))) = stream_end(&messages) else {
        bail!("the fetch proposed no cursor: {messages:?}");
    };
    assert_eq!(cursor, "2026-10-25T18:00:00Z;");
    assert_eq!(stopped(&messages), Some(false));

    let api = FakeGmailApi::listing(&[after])?;
    let mut request = fetch_request(Some(&cursor))?;
    request.window_end = time("2026-10-25T19:00:00Z")?;
    let messages = run_fetch(&api, &request)?;
    assert_eq!(pointers(&messages), ["gmail:00000000000000c1"]);
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some("2026-10-25T19:00:00Z;00000000000000c1".to_owned())
        ))
    );
    Ok(())
}

/// A message dated later than any clock has reached did not arrive after the window: its date is
/// wrong. The window stores it at its end with a warning that names it and its date, and the
/// cursor names it as seen, so the next fetch does not store it again.
#[test]
fn a_message_dated_in_the_future_is_stored_at_the_window_end() -> Result<()> {
    let api = FakeGmailApi::listing(&[
        message("00000000000000d1", "2100-01-01T00:00:00Z", "skewed")?,
        message("00000000000000d2", "2026-10-25T16:00:00Z", "first")?,
    ])?;
    let request = fetch_request(None)?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(
        records(&messages)
            .iter()
            .map(|record| (record.pointer.clone(), record.ts, record.context))
            .collect::<Vec<_>>(),
        [
            (
                "gmail:00000000000000d1".to_owned(),
                request.window_end,
                false
            ),
            (
                "gmail:00000000000000d2".to_owned(),
                time("2026-10-25T16:00:00Z")?,
                false
            ),
        ]
    );
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some("2026-10-25T18:00:00Z;00000000000000d1".to_owned())
        ))
    );
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("00000000000000d1")
                && warning.contains("2100-01-01T00:00:00Z")),
        "{:?}",
        warnings(&messages)
    );
    Ok(())
}

/// A thread holding more messages than the search lists of it, whose listed messages are all
/// candidates, is read whole with `get_thread`, so its new mail beyond the five listed is
/// stored. Control: when one of the listed messages was seen, the thread lists the newest of its
/// mail, and `get_thread` is not called.
#[test]
fn a_thread_of_more_than_five_new_messages_is_read_whole() -> Result<()> {
    let all = (1..=7)
        .map(|index| {
            message(
                &format!("00000000000000e{index}"),
                &format!("2026-10-25T17:0{index}:00Z"),
                "reply",
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let listed = all.iter().skip(2).collect::<Vec<_>>();
    let api = FakeGmailApi {
        found: vec![thread(THREAD, 7, &listed)],
        messages: by_id(&all)?,
        threads: BTreeMap::from([(THREAD.to_owned(), all.clone())]),
        ..FakeGmailApi::default()
    };
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    let ids = (1..=7)
        .map(|index| format!("00000000000000e{index}"))
        .collect::<Vec<_>>();
    assert_eq!(
        pointers(&messages),
        ids.iter()
            .map(|id| format!("gmail:{id}"))
            .collect::<Vec<_>>()
    );
    let mut calls = vec![
        search("2026-10-25T16:00:00Z")?,
        format!("thread ids {THREAD}"),
    ];
    calls.extend(ids.iter().map(|id| format!("message {id} PLAIN_TEXT")));
    assert_eq!(api.calls(), calls);

    let api = FakeGmailApi {
        found: vec![thread(THREAD, 7, &listed)],
        messages: by_id(&all)?,
        threads: BTreeMap::from([(THREAD.to_owned(), all)]),
        ..FakeGmailApi::default()
    };
    let messages = run_fetch(
        &api,
        &fetch_request(Some("2026-10-25T17:00:00Z;00000000000000e3"))?,
    )?;
    assert_eq!(
        pointers(&messages),
        [
            "gmail:00000000000000e4",
            "gmail:00000000000000e5",
            "gmail:00000000000000e6",
            "gmail:00000000000000e7"
        ]
    );
    assert!(
        !api.calls()
            .iter()
            .any(|call| call.starts_with("thread ids")),
        "{:?}",
        api.calls()
    );
    Ok(())
}

/// With nothing new, a fetch makes one call: one page of `search_threads`. A thread that holds
/// more messages than it lists, whose listed messages were all seen, is not read with
/// `get_thread`, and a message dated before the overlap is not read.
#[test]
fn a_fetch_with_nothing_new_makes_one_search_call() -> Result<()> {
    let seen = (1..=5)
        .map(|index| {
            message(
                &format!("00000000000000f{index}"),
                &format!("2026-10-25T17:1{index}:00Z"),
                "seen",
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let older = message("00000000000000f9", "2026-10-25T15:00:00Z", "older")?;
    let api = FakeGmailApi {
        found: vec![
            thread(THREAD, 9, &seen.iter().collect::<Vec<_>>()),
            thread("dddddddddddddddd", 3, &[&older]),
        ],
        messages: by_id(&seen)?,
        ..FakeGmailApi::default()
    };
    let cursor = "2026-10-25T17:45:00Z;00000000000000f1,00000000000000f2,00000000000000f3,00000000000000f4,00000000000000f5";
    let messages = run_fetch(&api, &fetch_request(Some(cursor))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(api.calls(), [search("2026-10-25T16:45:00Z")?]);
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some("2026-10-25T18:00:00Z;00000000000000f1,00000000000000f2,00000000000000f3,00000000000000f4,00000000000000f5".to_owned())
        ))
    );
    Ok(())
}

/// Through Gmail's MCP server, that one call is one `search_threads` POST of metadata alone, 50
/// threads a page, which the usage file counts as 10 requests of the day's allowance.
#[test]
fn a_fetch_with_nothing_new_costs_one_search_page_of_the_allowance() -> Result<()> {
    use crate::api::google::fake_google::{FakeGoogle, McpReply, McpRoute};
    use crate::api::google::{usage, Mcp, Product, Usage};

    let seen = message("00000000000000f1", "2026-10-25T17:10:00Z", "seen")?;
    let server = FakeGoogle::start_mcp(vec![McpRoute::new(
        "gmail",
        "search_threads",
        McpReply::Structured(json!({"threads": [thread(THREAD, 1, &[&seen])]})),
    )])?;
    let dir = tempfile::tempdir()?;
    let api = McpGmailApi::new(Mcp::for_test(
        Product::Gmail,
        server.base(),
        "ya29.test",
        "0123456789ab",
        Usage::new(dir.path().to_path_buf(), "gmail".to_owned()),
        || DateTime::from_timestamp(1_792_951_200, 0).unwrap_or_default(),
    ));
    let messages = run_fetch(
        &api,
        &fetch_request(Some("2026-10-25T17:45:00Z;00000000000000f1"))?,
    )?;
    let counted: Value = serde_json::from_slice(&std::fs::read(dir.path().join(usage::FILE))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    let calls = server.mcp_calls()?;
    let [call] = calls.as_slice() else {
        bail!("one call was expected: {calls:?}");
    };
    assert_eq!(call.tool, "search_threads");
    assert_eq!(
        call.arguments,
        json!({
            "query": format!(
                "-category:promotions -category:social after:{}",
                seconds("2026-10-25T16:45:00Z")?
            ),
            "view": "THREAD_VIEW_METADATA_ONLY",
            "pageSize": 50
        })
    );
    assert_eq!(
        counted.pointer("/2026-10-25/0123456789ab/products/gmail/requests"),
        Some(&json!(10)),
        "{counted}"
    );
    Ok(())
}

/// A listed message carrying a label the configured query excludes (`-category:promotions`),
/// or `SPAM` or `TRASH`, is dropped by its labels without being read, and the cursor names it
/// as seen.
#[test]
fn a_message_with_an_excluded_label_is_dropped_unread() -> Result<()> {
    let promoted = with(
        message("0000000000000201", "2026-10-25T17:10:00Z", "sale")?,
        "labelIds",
        json!(["CATEGORY_PROMOTIONS"]),
    );
    let spam = with(
        message("0000000000000202", "2026-10-25T17:20:00Z", "spam")?,
        "labelIds",
        json!(["SPAM"]),
    );
    let api = FakeGmailApi::listing(&[promoted, spam])?;
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(api.calls(), [search("2026-10-25T16:00:00Z")?]);
    assert_eq!(
        stream_end(&messages),
        Some((
            StreamStatus::Ok,
            Some("2026-10-25T18:00:00Z;0000000000000201,0000000000000202".to_owned())
        ))
    );
    Ok(())
}

/// A message the search names and Gmail answers is gone is skipped with a warning, and the
/// stream reads on to the window end.
#[test]
fn a_message_gmail_no_longer_holds_is_skipped_with_a_warning() -> Result<()> {
    let gone = message("0000000000000301", "2026-10-25T17:10:00Z", "gone")?;
    let kept = message("0000000000000302", "2026-10-25T17:20:00Z", "kept")?;
    let mut api = FakeGmailApi::listing(&[gone, kept])?;
    api.messages.remove("0000000000000301");
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    assert_eq!(pointers(&messages), ["gmail:0000000000000302"]);
    assert!(matches!(
        stream_end(&messages),
        Some((StreamStatus::Ok, Some(_)))
    ));
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("1 message(s)")),
        "{:?}",
        warnings(&messages)
    );
    Ok(())
}

/// A message Gmail gives without the date its record's time comes from ends the stream with no
/// cursor, so the stored one stands and the next fetch reads it again.
#[test]
fn a_message_without_its_date_ends_the_stream_and_keeps_the_cursor() -> Result<()> {
    let dated = message("0000000000000401", "2026-10-25T17:10:00Z", "dated")?;
    let undated = without(
        message("0000000000000402", "2026-10-25T17:20:00Z", "undated")?,
        "internalDate",
    );
    let api = FakeGmailApi::listing(&[dated, undated])?;
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    assert_eq!(pointers(&messages), [] as [String; 0]);
    assert_eq!(stream_end(&messages), Some((StreamStatus::Error, None)));
    assert!(
        stream_error(&messages).is_some_and(|error| error.contains("internalDate")),
        "{messages:?}"
    );
    Ok(())
}

/// A cursor more than seven days before the window end lists one slice: from an hour before its
/// time to seven days after it, in the same term form, and names the slice's end. Gmail searches
/// by the time a message came, so the search runs a day past that end for mail dated in the slice
/// that came after it, which the next slice would take for older mail. The stream
/// stopped short of the window end, so the fetch counts its lag on from the last window it read
/// to its end.
#[test]
fn a_long_gap_is_listed_one_slice_at_a_time() -> Result<()> {
    let early = message("0000000000000501", "2026-10-03T12:00:00Z", "early")?;
    let late = message("0000000000000502", "2026-10-20T12:00:00Z", "late")?;
    let api = FakeGmailApi::listing(&[early, late])?;
    let request = fetch_request(Some("2026-10-01T00:00:00Z;"))?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(pointers(&messages), ["gmail:0000000000000501"]);
    assert_eq!(
        stream_end(&messages),
        Some((StreamStatus::Ok, Some("2026-10-08T00:00:00Z;".to_owned())))
    );
    assert_eq!(stopped(&messages), Some(true));
    assert_eq!(
        api.calls().first(),
        Some(&format!(
            "search -category:promotions -category:social after:{} before:{}",
            seconds("2026-09-30T23:00:00Z")?,
            seconds("2026-10-09T00:00:00Z")?
        ))
    );
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("through 2026-10-08T00:00:00Z")),
        "{:?}",
        warnings(&messages)
    );
    let six_hours_before = time("2026-10-25T12:00:00Z")?;
    assert_eq!(
        crate::lag::testing::lag_after(&request, &messages, six_hours_before)?
            .map(|lag| lag.seconds),
        Some(21_600)
    );
    Ok(())
}

/// The search's time terms are in seconds since the epoch; the other form, by date, lists from
/// the day before the start's date and up to two days after the end's, so the midnights Gmail
/// reads the dates as cover the span in any time zone.
#[test]
fn the_time_terms_name_seconds_or_dates_that_cover_the_span() -> Result<()> {
    let from = time("2026-10-25T00:30:00Z")?;
    let end = time("2026-11-01T23:30:00Z")?;
    assert_eq!(
        time_terms(true, from, Some(end)),
        format!("after:{} before:{}", from.timestamp(), end.timestamp())
    );
    assert_eq!(
        time_terms(true, from, None),
        format!("after:{}", from.timestamp())
    );
    assert_eq!(
        time_terms(false, from, Some(end)),
        "after:2026/10/24 before:2026/11/03"
    );
    assert_eq!(time_terms(false, from, None), "after:2026/10/24");
    Ok(())
}

/// A record takes its fields from the message `get_message` gives: the pointer and thread from
/// its ids, the author from its sender with the name Google gives it, the title from its subject,
/// the time from `internalDate` (not its `date`), the message itself as its raw data, and a text
/// of today's layout: its ids, `From`, `To` and `Cc` written as headers write them, a name that
/// holds a comma quoted, `Subject`, `Date`, a blank line and its text.
#[test]
fn a_record_takes_its_fields_from_the_mcp_message() -> Result<()> {
    let message = json!({
        "id": "0000000000000601",
        "threadId": "eeeeeeeeeeeeeeee",
        "internalDate": "1792944000000",
        "date": "2026-10-25T16:00:05Z",
        "subject": "Quarterly plan",
        "snippet": "Ship it Friday.",
        "sender": "ada@example.org",
        "toRecipients": ["grace@example.org", "team@example.org"],
        "ccRecipients": ["lin@example.org"],
        "bccRecipients": ["boss@example.org"],
        "addressDisplayNames": [
            {"emailAddress": "ada@example.org", "displayName": "Ada Lovelace"},
            {"emailAddress": "grace@example.org", "displayName": "Hopper, Grace"}
        ],
        "labelIds": ["INBOX"],
        "plaintextBody": "Ship it Friday.",
        "viewUrl": "https://mail.google.com/mail/u/0/#all/0000000000000601"
    });
    let record = record_from_message(&message)?;

    assert_eq!(record.pointer, "gmail:0000000000000601");
    assert_eq!(
        record.thread.as_deref(),
        Some("gmail:thread/eeeeeeeeeeeeeeee")
    );
    assert_eq!(record.aliases, ["0000000000000601", "eeeeeeeeeeeeeeee"]);
    assert_eq!(
        record.author.as_deref(),
        Some("Ada Lovelace <ada@example.org>")
    );
    assert_eq!(record.title.as_deref(), Some("Quarterly plan"));
    assert_eq!(record.ts, time("2026-10-25T16:00:00Z")?);
    assert_eq!(record.label.as_deref(), Some("gmail"));
    assert_eq!(record.raw, message);
    assert_eq!(
        record.text,
        "Message-Id: 0000000000000601\n\
         Thread-Id: eeeeeeeeeeeeeeee\n\
         From: Ada Lovelace <ada@example.org>\n\
         To: \"Hopper, Grace\" <grace@example.org>, team@example.org\n\
         Cc: lin@example.org\n\
         Subject: Quarterly plan\n\
         Date: 2026-10-25T16:00:05Z\n\
         \n\
         Ship it Friday."
    );
    assert_eq!(
        single_mailbox(record.author.as_deref().unwrap_or_default()).as_deref(),
        Some("ada@example.org")
    );
    Ok(())
}

/// A message whose `PLAIN_TEXT` answer holds no text is read again with `FULL_CONTENT`, and its
/// record's text is the HTML with its tags taken out and its entities decoded.
#[test]
fn a_message_without_plain_text_is_read_with_its_html() -> Result<()> {
    let plain = without(
        message("0000000000000701", "2026-10-25T17:10:00Z", "")?,
        "plaintextBody",
    );
    let full = with(
        plain.clone(),
        "htmlBody",
        json!("<p>Hello &amp; goodbye</p>"),
    );
    let mut api = FakeGmailApi::listing(&[plain])?;
    api.full = by_id(std::slice::from_ref(&full))?;
    let messages = run_fetch(&api, &fetch_request(Some("2026-10-25T17:00:00Z;"))?)?;

    let [record] = records(&messages)
        .try_into()
        .map_err(|records: Vec<_>| anyhow::anyhow!("one record was expected: {records:?}"))?;
    assert!(
        record.text.ends_with("\n\nHello & goodbye"),
        "{}",
        record.text
    );
    assert_eq!(record.raw, full);
    assert_eq!(
        api.calls(),
        [
            search("2026-10-25T16:00:00Z")?,
            "message 0000000000000701 PLAIN_TEXT".to_owned(),
            "message 0000000000000701 FULL_CONTENT".to_owned(),
        ]
    );
    Ok(())
}

/// `header` and `headers` read both shapes of message the store holds: a REST message's
/// `payload.headers`, the name compared without regard to case, and an MCP message's fields,
/// `From` its sender's address, `To`, `Cc` and `Bcc` one value for each recipient, `Subject` and
/// `Date`; an MCP message has no other header.
#[test]
fn header_reads_a_rest_message_and_an_mcp_message() {
    let rest = json!({
        "id": "0000000000000801",
        "payload": {"headers": [
            {"name": "fRoM", "value": "Person <person@example.com>"},
            {"name": "To", "value": "ada@example.org, grace@example.org"},
            {"name": "List-Id", "value": "<busy.example-org.github.com>"},
            {"name": "X-GitHub-Reason", "value": "mention"},
            {"name": "X-GitHub-Reason", "value": "author"}
        ]}
    });
    assert_eq!(header(&rest, "From"), Some("Person <person@example.com>"));
    assert_eq!(
        header(&rest, "to"),
        Some("ada@example.org, grace@example.org")
    );
    assert_eq!(
        header(&rest, "List-ID"),
        Some("<busy.example-org.github.com>")
    );
    assert_eq!(
        headers(&rest, "X-GitHub-Reason").collect::<Vec<_>>(),
        ["mention", "author"]
    );
    assert_eq!(header(&rest, "Subject"), None);

    let mcp = json!({
        "id": "0000000000000802",
        "subject": "Plan",
        "date": "2026-10-25T16:00:00Z",
        "sender": "ada@example.org",
        "toRecipients": ["grace@example.org", "team@example.org"],
        "ccRecipients": ["lin@example.org"],
        "bccRecipients": ["boss@example.org"],
        "addressDisplayNames": [{"emailAddress": "ada@example.org", "displayName": "Ada"}]
    });
    assert_eq!(header(&mcp, "from"), Some("ada@example.org"));
    assert_eq!(
        headers(&mcp, "To").collect::<Vec<_>>(),
        ["grace@example.org", "team@example.org"]
    );
    assert_eq!(header(&mcp, "CC"), Some("lin@example.org"));
    assert_eq!(header(&mcp, "Bcc"), Some("boss@example.org"));
    assert_eq!(header(&mcp, "Subject"), Some("Plan"));
    assert_eq!(header(&mcp, "Date"), Some("2026-10-25T16:00:00Z"));
    for absent in ["List-Id", "Reply-To", "Message-Id", "X-GitHub-Reason"] {
        assert_eq!(header(&mcp, absent), None, "{absent}");
    }
}

/// A resolve reads `gmail:<id>` with `get_message` and `gmail:thread/<id>` with `get_thread`,
/// and answers their records in time order.
#[test]
fn a_resolve_reads_a_message_and_a_thread() -> Result<()> {
    let first = message("0000000000000901", "2026-10-25T16:00:00Z", "first")?;
    let second = message("0000000000000902", "2026-10-25T17:00:00Z", "second")?;
    let api = FakeGmailApi {
        messages: by_id(std::slice::from_ref(&first))?,
        threads: BTreeMap::from([(THREAD.to_owned(), vec![second, first])]),
        ..FakeGmailApi::default()
    };
    let output = run_resolve(
        &api,
        &json!({}),
        &["gmail:0000000000000901", "gmail:thread/cccccccccccccccc"],
    )?;

    assert_eq!(
        api.calls(),
        [
            "message 0000000000000901 PLAIN_TEXT",
            "thread cccccccccccccccc"
        ]
    );
    assert_eq!(
        pointers(&output),
        [
            "gmail:0000000000000901",
            "gmail:0000000000000901",
            "gmail:0000000000000902"
        ]
    );
    Ok(())
}

/// A thread resolve reads every message of the thread with `get_thread` (`PLAIN_TEXT`), which
/// gives a message that is HTML alone no text, so such a message is read again with
/// `FULL_CONTENT`, as a fetch reads it, and its record's text is the HTML with its tags taken
/// out and its entities decoded. A message with text is not read again.
#[test]
fn a_thread_resolve_reads_a_message_without_plain_text_with_its_html() -> Result<()> {
    let plain = without(
        message("0000000000000903", "2026-10-25T16:00:00Z", "")?,
        "plaintextBody",
    );
    let full = with(
        plain.clone(),
        "htmlBody",
        json!("<p>Hello &amp; goodbye</p>"),
    );
    let text = message("0000000000000904", "2026-10-25T17:00:00Z", "Plain words")?;
    let api = FakeGmailApi {
        full: by_id(std::slice::from_ref(&full))?,
        threads: BTreeMap::from([(THREAD.to_owned(), vec![plain, text])]),
        ..FakeGmailApi::default()
    };
    let output = run_resolve(&api, &json!({}), &["gmail:thread/cccccccccccccccc"])?;

    let [html, plain] = records(&output)
        .try_into()
        .map_err(|records: Vec<_>| anyhow::anyhow!("two records were expected: {records:?}"))?;
    assert_eq!(html.pointer, "gmail:0000000000000903");
    assert!(html.text.ends_with("\n\nHello & goodbye"), "{}", html.text);
    assert_eq!(html.raw, full);
    assert!(plain.text.ends_with("\n\nPlain words"), "{}", plain.text);
    assert_eq!(
        api.calls(),
        [
            "thread cccccccccccccccc",
            "message 0000000000000903 FULL_CONTENT"
        ]
    );
    Ok(())
}
