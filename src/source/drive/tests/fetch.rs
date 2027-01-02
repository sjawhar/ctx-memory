//! Drive listings, cursors, their migration from the changes feed, and the Meet folder.

use super::fixtures::*;

const PLAN: &str = "1QuarterlyPlanExample0000000";
const LATER: &str = "1LaterEditExample00000000000";
const NOTES: &str = "1WeeklySyncTranscript0000000";
/// The shared drive the migration rows follow.
const DRIVE: &str = "0AEXAMPLEDRIVE";

fn shared() -> String {
    format!("shared-drive:{DRIVE}")
}

/// A first fetch lists the backfill window by time, with no upper bound, reads each file's text,
/// and names the window end and the revisions it saw in the hour before it. The stream read to
/// the window end, so it is not behind.
#[test]
fn a_first_fetch_lists_the_backfill_window_and_names_the_window_end() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![document(PLAN, "Quarterly plan")],
        )],
        texts: texts(&[(PLAN, "The plan is to ship in March.")]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), None)?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(
        api.searches(),
        [format!(
            "modifiedTime > '2026-10-24T18:00:00Z' and trashed = false{NO_REFERENCES}"
        )]
    );
    assert_eq!(pointers(&messages), [format!("drive:{PLAN}")]);
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!("2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z"))
    );
    assert_eq!(stream_stopped(&messages, STREAM_DRIVE), Some(false));
    let six_hours_before = at("2026-10-25T12:00:00Z")?;
    assert_eq!(
        crate::lag::testing::lag_after(&request, &messages, six_hours_before)?
            .map(|lag| lag.seconds),
        Some(0)
    );
    Ok(())
}

/// The cursor forms 0.3.9 and v0.4.22 wrote while `drive` and each shared drive followed Drive's
/// changes feed — a page token with the time stored through (`<token>@<rfc3339>`), a slice's end
/// with the token taken first (`<rfc3339>#<token>`), and v0.4.22's rewind of one, which adds the
/// time the catch-up began (`<began>/<rfc3339>#<token>`) — and the bare time an earlier build
/// wrote, a rewind hands, and the `meet` stream always wrote: each lists from an hour before the
/// time it names, with no revision seen, so a file changed in that hour is read, and names the
/// new cursor.
#[test]
fn every_cursor_an_earlier_build_wrote_lists_from_an_hour_before_its_time() -> Result<()> {
    let overlapped = document_at(LATER, "Late edit", "2026-10-23T23:30:00Z");
    let streams = [
        (
            STREAM_DRIVE.to_owned(),
            json!({"meet": false}),
            vec![("modifiedTime >".to_owned(), vec![overlapped.clone()])],
            String::new(),
        ),
        (
            shared(),
            json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
            vec![(format!("'{DRIVE}' in ancestors"), vec![overlapped.clone()])],
            format!("'{DRIVE}' in ancestors and "),
        ),
        (
            STREAM_MEET.to_owned(),
            json!({"changes": false}),
            meet_listings(vec![overlapped.clone()]),
            format!("'{MEET_FOLDER}' in ancestors and "),
        ),
    ];
    for (stream, config, listings, scope) in streams {
        for cursor in [
            "token-9@2026-10-24T00:00:00Z",
            "2026-10-24T00:00:00Z#token-9",
            "2026-10-20T00:00:00Z/2026-10-24T00:00:00Z#token-9",
            "2026-10-24T00:00:00Z",
        ] {
            let api = FakeDriveApi {
                listings: listings.clone(),
                texts: texts(&[(LATER, "Edited an hour before the old cursor.")]),
                ..FakeDriveApi::default()
            };
            let messages = run_fetch(&api, &request(config.clone(), Some((&stream, cursor)))?)?;

            let label = format!("{stream} {cursor}");
            assert!(
                api.searches().contains(&format!(
                    "{scope}modifiedTime > '2026-10-23T23:00:00Z' and trashed = false{NO_REFERENCES}"
                )),
                "{label}: {:?}",
                api.searches()
            );
            assert_eq!(pointers(&messages), [format!("drive:{LATER}")], "{label}");
            assert_eq!(
                stream_cursor(&messages, &stream).as_deref(),
                Some("2026-10-25T18:00:00Z;"),
                "{label}"
            );
        }
    }
    Ok(())
}

/// The cursors a deployment holds today move on their first fetch through MCP: a `drive` cursor
/// of a changes token and a time lists from an hour before that time, and a `meet` cursor months
/// behind lists one slice of seven days from an hour before it, names the slice's end and says
/// the stream stopped before the window end.
#[test]
fn the_cursors_a_deployment_holds_today_move_on_from_their_times() -> Result<()> {
    let api = FakeDriveApi {
        listings: meet_listings(Vec::new()),
        ..FakeDriveApi::default()
    };
    let mut request = request(
        json!({}),
        Some((STREAM_DRIVE, "250128@2026-12-23T04:21:21Z")),
    )?;
    request
        .cursors
        .insert(STREAM_MEET.to_owned(), "2026-08-05T06:43:11Z".to_owned());
    request.window_end = at("2026-12-23T04:36:21Z")?;
    let messages = run_fetch(&api, &request)?;

    let searches = api.searches();
    for query in [
        format!("'{MEET_FOLDER}' in ancestors and modifiedTime > '2026-08-05T05:43:11Z' and modifiedTime <= '2026-08-12T06:43:11Z' and trashed = false{NO_REFERENCES}"),
        format!("modifiedTime > '2026-12-23T03:21:21Z' and trashed = false{NO_REFERENCES}"),
    ] {
        assert!(searches.contains(&query), "{query}: {searches:?}");
    }
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE).as_deref(),
        Some("2026-12-23T04:36:21Z;")
    );
    assert_eq!(stream_stopped(&messages, STREAM_DRIVE), Some(false));
    assert_eq!(
        stream_cursor(&messages, STREAM_MEET).as_deref(),
        Some("2026-08-12T06:43:11Z;")
    );
    assert_eq!(stream_stopped(&messages, STREAM_MEET), Some(true));
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning
                .contains("the Meet folder is stored through 2026-08-05T06:43:11Z")),
        "{:?}",
        warnings(&messages)
    );
    Ok(())
}

/// A bare changes token, which an earlier build wrote before cursors carried a time, names no
/// time to list from: the stream stops with an error that asks for a rewind, lists nothing and
/// proposes no cursor, and a stream beside it reads on.
#[test]
fn a_changes_token_with_no_time_stops_its_stream_and_asks_for_a_rewind() -> Result<()> {
    for (stream, config) in [
        (STREAM_DRIVE.to_owned(), json!({"meet": false})),
        (
            shared(),
            json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
        ),
    ] {
        let api = FakeDriveApi::default();
        let messages = run_fetch(&api, &request(config, Some((&stream, "250128")))?)?;

        let error = stream_error(&messages, &stream)
            .with_context(|| format!("{stream}: the bare token did not stop the stream"))?;
        assert!(
            error.contains("250128") && error.contains("[[ingest.rewind]]"),
            "{stream}: {error}"
        );
        assert_eq!(api.searches(), Vec::<String>::new(), "{stream}");
    }
    Ok(())
}

/// A listing asks from an hour before the time its cursor names and skips every revision the
/// cursor names as seen, reading none of its text, but reads a newer revision of the same file
/// and a file it never saw. The cursor names the window end and the revisions seen in the hour
/// before it, read or not; the next fetch, whose listing names both again, reads nothing.
#[test]
fn a_listing_skips_a_seen_revision_and_reads_a_newer_one_of_the_same_file() -> Result<()> {
    let (first, second, third) = (
        "1FirstFileExample00000000000",
        "1SecondFileExample0000000000",
        "1ThirdFileExample00000000000",
    );
    let mut api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![
                document_at(first, "First", "2026-10-25T16:45:00Z"),
                document_at(second, "Second", "2026-10-25T17:10:00Z"),
                document_at(third, "Third", "2026-10-25T17:40:00Z"),
            ],
        )],
        texts: texts(&[(first, "first"), (second, "second"), (third, "third")]),
        ..FakeDriveApi::default()
    };
    let cursor =
        format!("2026-10-25T17:30:00Z;{first}@2026-10-25T16:45:00Z,{second}@2026-10-25T16:50:00Z");
    let messages = run_fetch(
        &api,
        &request(json!({"meet": false}), Some((STREAM_DRIVE, &cursor)))?,
    )?;

    assert_eq!(
        api.searches(),
        [format!(
            "modifiedTime > '2026-10-25T16:30:00Z' and trashed = false{NO_REFERENCES}"
        )]
    );
    assert!(!api.asked("read", first), "{:?}", api.calls.borrow());
    assert_eq!(
        pointers(&messages),
        [format!("drive:{second}"), format!("drive:{third}")]
    );
    let next =
        format!("2026-10-25T18:00:00Z;{second}@2026-10-25T17:10:00Z,{third}@2026-10-25T17:40:00Z");
    assert_eq!(stream_cursor(&messages, STREAM_DRIVE), Some(next.clone()));

    // What Google lists from an hour before the new cursor's time.
    api.listings = vec![(
        "modifiedTime >".to_owned(),
        vec![
            document_at(second, "Second", "2026-10-25T17:10:00Z"),
            document_at(third, "Third", "2026-10-25T17:40:00Z"),
        ],
    )];
    api.calls.borrow_mut().clear();
    let mut again = request(json!({"meet": false}), Some((STREAM_DRIVE, &next)))?;
    again.window_end = at("2026-10-25T18:15:00Z")?;
    let messages = run_fetch(&api, &again)?;
    assert_eq!(pointers(&messages), Vec::<String>::new());
    assert_eq!(
        *api.calls.borrow(),
        [format!(
            "search modifiedTime > '2026-10-25T17:00:00Z' and trashed = false{NO_REFERENCES}"
        )]
    );
    // The second file's revision is now more than an hour before the cursor's time.
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!("2026-10-25T18:15:00Z;{third}@2026-10-25T17:40:00Z"))
    );
    Ok(())
}

/// Google may name a file on more than one page, at a later time when it changed while the
/// listing paged on: the file is read once, at its latest time.
#[test]
fn a_file_a_listing_names_twice_is_read_once_at_its_latest_time() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![
                document_at(PLAN, "Quarterly plan", "2026-10-25T17:00:00Z"),
                document_at(PLAN, "Quarterly plan, revised", "2026-10-25T17:20:00Z"),
                document_at(PLAN, "Quarterly plan", "2026-10-25T17:00:00Z"),
            ],
        )],
        texts: texts(&[(PLAN, "The plan is to ship in March.")]),
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(&api, &request(json!({"meet": false}), None)?)?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.title.as_deref(), Some("Quarterly plan, revised"));
    assert_eq!(record.ts, at("2026-10-25T17:20:00Z")?);
    assert_eq!(
        api.calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with("read "))
            .count(),
        1
    );
    Ok(())
}

/// A file changed after the window ended is left out of the window, with a warning, and the
/// cursor names the window end; the next fetch, which lists from an hour before it, stores the
/// file in its own window and skips the one it already stored.
#[test]
fn a_file_changed_after_the_window_is_stored_by_the_next_window() -> Result<()> {
    let plan = document_at(PLAN, "Quarterly plan", "2026-10-25T17:30:00Z");
    let later = document_at(LATER, "Later edit", "2026-10-25T18:30:00Z");
    let api = FakeDriveApi {
        listings: vec![("modifiedTime >".to_owned(), vec![plan, later])],
        texts: texts(&[
            (PLAN, "The plan is to ship in March."),
            (LATER, "Edited after the window ended."),
        ]),
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(&api, &request(json!({"meet": false}), None)?)?;

    assert_eq!(pointers(&messages), [format!("drive:{PLAN}")]);
    assert!(!api.asked("read", LATER), "{:?}", api.calls.borrow());
    let cursor = stream_cursor(&messages, STREAM_DRIVE).context("the first run moved on")?;
    assert_eq!(
        cursor,
        format!("2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:30:00Z")
    );
    assert_eq!(stream_stopped(&messages, STREAM_DRIVE), Some(false));
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("1 Drive file(s) changed after the window ended")),
        "{:?}",
        warnings(&messages)
    );

    api.calls.borrow_mut().clear();
    let mut next = request(json!({"meet": false}), Some((STREAM_DRIVE, &cursor)))?;
    next.window_end = at("2026-10-25T19:00:00Z")?;
    let messages = run_fetch(&api, &next)?;
    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want the later file alone, got {records:?}");
    };
    assert_eq!(record.pointer, format!("drive:{LATER}"));
    assert!(!api.asked("read", PLAN), "{:?}", api.calls.borrow());
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!("2026-10-25T19:00:00Z;{LATER}@2026-10-25T18:30:00Z"))
    );
    Ok(())
}

/// A modified time this far ahead can only come from a wrong clock: nothing changed it yet.
const FUTURE: &str = "2100-01-01T00:00:00Z";

/// A file dated later than any clock has reached is stored at the window end, its raw data
/// keeping the date Drive gave, with a warning, and it does not hold the cursor; the cursor names
/// it as seen, so the next fetch, which lists it again, does not store it again.
#[test]
fn a_file_dated_in_the_future_is_stored_once_and_does_not_hold_the_cursor() -> Result<()> {
    let skewed = "1SkewedClockExample000000000";
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![
                document(PLAN, "Quarterly plan"),
                document_at(skewed, "Skewed clock", FUTURE),
            ],
        )],
        texts: texts(&[
            (skewed, "Dated by a wrong clock."),
            (PLAN, "The plan is to ship in March."),
        ]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let stored = records
        .iter()
        .find(|record| record.pointer == format!("drive:{skewed}"))
        .context("the future-dated file is stored")?;
    assert_eq!(stored.ts, request.window_end);
    assert_eq!(
        stored.raw.get("modifiedTime").and_then(Value::as_str),
        Some(FUTURE)
    );
    assert_eq!(records.len(), 2);
    assert!(
        warnings(&messages).iter().any(|warning| warning
            .contains(&format!("drive:{skewed}"))
            && warning.contains(FUTURE)),
        "{:?}",
        warnings(&messages)
    );
    let cursor = stream_cursor(&messages, STREAM_DRIVE).context("the run moved on")?;
    assert_eq!(
        cursor,
        format!("2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z,{skewed}@{FUTURE}")
    );

    let mut next = request.clone();
    next.cursors.insert(STREAM_DRIVE.to_owned(), cursor.clone());
    next.window_end = at("2026-10-25T18:15:00Z")?;
    let messages = run_fetch(&api, &next)?;
    assert_eq!(pointers(&messages), Vec::<String>::new());
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!("2026-10-25T18:15:00Z;{skewed}@{FUTURE}"))
    );
    Ok(())
}

/// The run reads a file moments after the window ends: its date is believable, so it belongs to
/// the next window, which lists from before this one's end.
#[test]
fn a_file_changed_minutes_after_a_window_that_ends_now_waits_for_the_next() -> Result<()> {
    let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).context("the time now")?;
    let later = (now + chrono::Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![document_at(LATER, "Later edit", &later)],
        )],
        ..FakeDriveApi::default()
    };
    let mut request = request(json!({"meet": false}), None)?;
    request.window_end = now;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(records(&messages).len(), 0);
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!(
            "{};",
            now.to_rfc3339_opts(SecondsFormat::Secs, true)
        ))
    );
    Ok(())
}

/// A first fetch whose backfill is longer than seven days lists the oldest seven, with an upper
/// bound, names the slice's end, warns, and says the stream stopped before the window end; the
/// next run lists the next slice from an hour before that end.
#[test]
fn a_long_gap_is_listed_one_slice_at_a_time() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![file_of(
                "1ChangedPdfExample0000000000",
                "Changed.pdf",
                "application/pdf",
                "2026-09-28T12:00:00Z",
            )],
        )],
        texts: texts(&[("1ChangedPdfExample0000000000", "A changed PDF.")]),
        ..FakeDriveApi::default()
    };
    let mut first = request(json!({"meet": false}), None)?;
    first.backfill_hours = 30 * 24;
    let messages = run_fetch(&api, &first)?;

    assert_eq!(records(&messages).len(), 1);
    assert_eq!(
        api.searches(),
        [format!("modifiedTime > '2026-09-25T18:00:00Z' and modifiedTime <= '2026-10-02T18:00:00Z' and trashed = false{NO_REFERENCES}")]
    );
    let cursor = stream_cursor(&messages, STREAM_DRIVE).context("the slice moved on")?;
    assert_eq!(cursor, "2026-10-02T18:00:00Z;");
    assert_eq!(stream_stopped(&messages, STREAM_DRIVE), Some(true));
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("this fetch lists it through 2026-10-02T18:00:00Z")),
        "{:?}",
        warnings(&messages)
    );
    let six_hours_before = at("2026-10-25T12:00:00Z")?;
    assert_eq!(
        crate::lag::testing::lag_after(&first, &messages, six_hours_before)?.map(|lag| lag.seconds),
        Some(21_600)
    );

    api.calls.borrow_mut().clear();
    let next = request(json!({"meet": false}), Some((STREAM_DRIVE, &cursor)))?;
    let messages = run_fetch(&api, &next)?;
    assert_eq!(
        api.searches(),
        [format!("modifiedTime > '2026-10-02T17:00:00Z' and modifiedTime <= '2026-10-09T18:00:00Z' and trashed = false{NO_REFERENCES}")]
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE).as_deref(),
        Some("2026-10-09T18:00:00Z;")
    );
    Ok(())
}

/// The `meet` stream finds the folder `meet_folder` names by its title, then lists every file
/// under it, in a meeting's folder or any deeper, with one query through `ancestors`; a folder
/// it lists is not recorded. Two folders of that title are listed in the same query.
#[test]
fn the_meet_folder_is_listed_through_its_ancestors() -> Result<()> {
    let notes = with(
        document(
            NOTES,
            "Weekly sync - 2026/10/25 09:00 PDT - Notes by Gemini",
        ),
        json!({"parentId": "1WeeklySyncMeetingFolder0000"}),
    );
    let api = FakeDriveApi {
        listings: meet_listings(vec![
            folder(
                "1WeeklySyncMeetingFolder0000",
                "Weekly sync - 2026/10/25 09:00 PDT",
            ),
            notes,
        ]),
        texts: texts(&[(NOTES, "Ada: let us ship it.")]),
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(&api, &request(json!({"changes": false}), None)?)?;

    assert_eq!(
        api.searches(),
        [
            "title = 'Google Meet' and mimeType = 'application/vnd.google-apps.folder' and trashed = false".to_owned(),
            format!("'{MEET_FOLDER}' in ancestors and modifiedTime > '2026-10-24T18:00:00Z' and trashed = false{NO_REFERENCES}"),
        ]
    );
    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want the notes alone, got {records:?}");
    };
    assert_eq!(record.stream, STREAM_MEET);
    assert_eq!(record.pointer, format!("drive:{NOTES}"));
    assert_eq!(record.text, "Ada: let us ship it.");
    assert_eq!(
        stream_cursor(&messages, STREAM_MEET),
        Some(format!("2026-10-25T18:00:00Z;{NOTES}@2026-10-25T17:00:00Z"))
    );

    let twice = FakeDriveApi {
        listings: vec![(
            "title = 'Google Meet'".to_owned(),
            vec![
                folder(MEET_FOLDER, "Google Meet"),
                folder("1OtherMeetFolderExample00000", "Google Meet"),
            ],
        )],
        ..FakeDriveApi::default()
    };
    run_fetch(&twice, &request(json!({"changes": false}), None)?)?;
    assert_eq!(
        twice.searches().get(1).map(String::as_str),
        Some(format!("('{MEET_FOLDER}' in ancestors or '1OtherMeetFolderExample00000' in ancestors) and modifiedTime > '2026-10-24T18:00:00Z' and trashed = false{NO_REFERENCES}").as_str())
    );
    Ok(())
}

#[test]
fn the_meet_cursor_holds_when_no_folder_has_the_title() -> Result<()> {
    // No folder answers the title, so nothing of the window was read for this stream.
    let api = FakeDriveApi::default();
    let request = request(
        json!({"changes": false}),
        Some((STREAM_MEET, "2026-10-24T09:00:00Z")),
    )?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(records(&messages).len(), 0);
    assert_eq!(api.searches().len(), 1);
    assert_eq!(
        stream_cursor(&messages, STREAM_MEET),
        Some("2026-10-24T09:00:00Z".to_owned())
    );
    // Nothing of the window was read: the stream did not read to its end.
    assert_eq!(stream_stopped(&messages, STREAM_MEET), Some(true));
    // The folder's title is a configured value, which can name what the deployment excludes:
    // the warning's own words leave it out, and only its detail, for the job log, names it.
    let (message, detail) = messages
        .iter()
        .find_map(|message| match message {
            Message::Warning {
                message, detail, ..
            } => Some((message.clone(), detail.clone())),
            _ => None,
        })
        .context("the missing folder warns")?;
    assert!(!message.contains("Google Meet"), "{message}");
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Google Meet")),
        "{detail:?}"
    );
    Ok(())
}

#[test]
fn folders_and_shortcuts_are_not_recorded() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![
                folder(
                    "1MeetingFolderExample0000000",
                    "Weekly sync - 2026/10/25 09:00 PDT",
                ),
                file_of(
                    "1NotesShortcutExample000000",
                    "Weekly sync - Notes by Gemini",
                    "application/vnd.google-apps.shortcut",
                    "2026-10-25T17:00:00Z",
                ),
            ],
        )],
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(&api, &request(json!({"meet": false}), None)?)?;

    assert_eq!(records(&messages).len(), 0);
    assert_eq!(warnings(&messages), [] as [String; 0]);
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE).as_deref(),
        Some("2026-10-25T18:00:00Z;")
    );
    Ok(())
}

/// A file the `meet` stream stored for the window is not repeated by `drive`, whose listing
/// names it too; each cursor names it as seen, so the next fetch reads it on neither stream.
#[test]
fn a_meet_document_is_not_repeated_in_the_drive_stream() -> Result<()> {
    let notes = document(NOTES, "Weekly sync - Notes by Gemini");
    let mut listings = meet_listings(vec![notes.clone()]);
    listings.push(("modifiedTime >".to_owned(), vec![notes]));
    let api = FakeDriveApi {
        listings,
        texts: texts(&[(NOTES, "Ada: let us ship it.")]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({}), None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want the Meet document once, got {records:?}");
    };
    assert_eq!(record.stream, STREAM_MEET);
    let seen = format!("2026-10-25T18:00:00Z;{NOTES}@2026-10-25T17:00:00Z");
    assert_eq!(stream_cursor(&messages, STREAM_MEET), Some(seen.clone()));
    assert_eq!(stream_cursor(&messages, STREAM_DRIVE), Some(seen.clone()));

    api.calls.borrow_mut().clear();
    let mut next = request.clone();
    next.cursors = BTreeMap::from([
        (STREAM_MEET.to_owned(), seen.clone()),
        (STREAM_DRIVE.to_owned(), seen),
    ]);
    let messages = run_fetch(&api, &next)?;
    assert_eq!(pointers(&messages), Vec::<String>::new());
    assert!(!api.asked("read", NOTES), "{:?}", api.calls.borrow());
    Ok(())
}

#[test]
fn a_file_drive_lists_malformed_ends_the_stream_with_its_cursor_unchanged() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            "modifiedTime >".to_owned(),
            vec![
                document(PLAN, "Quarterly plan"),
                // Drive answered without the field the record's timestamp comes from.
                json!({
                    "id": "1MalformedExample00000000000",
                    "title": "Malformed",
                    "mimeType": "application/vnd.google-apps.document"
                }),
            ],
        )],
        texts: texts(&[(PLAN, "The plan is to ship in March.")]),
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(
        &api,
        &request(
            json!({"meet": false}),
            Some((STREAM_DRIVE, "2026-10-25T12:00:00Z;")),
        )?,
    )?;

    assert_eq!(records(&messages).len(), 0);
    assert!(
        stream_error(&messages, STREAM_DRIVE).is_some_and(|error| error.contains("modifiedTime")),
        "{messages:?}"
    );
    Ok(())
}

/// A read that fails for a reason that is not the file itself — a daily limit, the credential, a
/// server — ends the stream with an error that names the file, stores nothing of it and proposes
/// no cursor, so the stored cursor stands and the next fetch reads the file again. A stream
/// beside it reads on.
#[test]
fn another_error_ends_the_stream_with_its_cursor_unchanged() -> Result<()> {
    let notes = document(NOTES, "Weekly sync - Notes by Gemini");
    let mut listings = meet_listings(vec![notes]);
    listings.push((
        "modifiedTime >".to_owned(),
        vec![document(PLAN, "Quarterly plan")],
    ));
    let api = FakeDriveApi {
        listings,
        texts: texts(&[(NOTES, "Ada: let us ship it.")]),
        failed: BTreeMap::from([(
            PLAN.to_owned(),
            "Google's daily limit of Drive MCP requests for this credential was reached on 2026-10-25 (Pacific)".to_owned(),
        )]),
        ..FakeDriveApi::default()
    };
    let messages = run_fetch(
        &api,
        &request(json!({}), Some((STREAM_DRIVE, "2026-10-25T12:00:00Z;")))?,
    )?;

    let error = stream_error(&messages, STREAM_DRIVE).context("the drive stream failed")?;
    assert!(
        error.contains(&format!("drive:{PLAN} Quarterly plan")) && error.contains("daily limit"),
        "{error}"
    );
    assert_eq!(pointers(&messages), [format!("drive:{NOTES}")]);
    assert!(stream_cursor(&messages, STREAM_MEET).is_some());
    Ok(())
}

#[test]
fn a_withheld_meet_transcript_is_read_and_logged_once() -> Result<()> {
    for excluded in [true, false] {
        let notes = document(NOTES, "Weekly sync - Notes by Gemini");
        let mut listings = meet_listings(vec![notes.clone()]);
        listings.push(("modifiedTime >".to_owned(), vec![notes]));
        let api = FakeDriveApi {
            listings,
            texts: texts(&[(NOTES, "Ada: the SYNTH-12 rollout ships.")]),
            ..FakeDriveApi::default()
        };
        let config = if excluded {
            json!({"exclude_keys": ["SYNTH"]})
        } else {
            json!({})
        };
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request(config, None)?)?;
        let logged = crate::source::content_net::tests::take_logged();
        let reads = api
            .calls
            .borrow()
            .iter()
            .filter(|call| **call == format!("read {NOTES}"))
            .count();
        assert_eq!(reads, 1, "excluded {excluded}: {:?}", api.calls.borrow());
        if excluded {
            assert!(records(&messages).is_empty(), "{messages:?}");
            assert_eq!(logged.len(), 1, "withheld twice: {logged:?}");
        } else {
            assert_eq!(records(&messages).len(), 1, "control: {messages:?}");
            assert!(logged.is_empty(), "control: {logged:?}");
        }
    }
    Ok(())
}

/// With nothing new, a fetch makes one listing per stream and the Meet folder's lookup, and no
/// other call: the hour each listing lists again holds only revisions its cursor names as seen,
/// so no text and no permission is asked for, even with an address in the net. That is 4 Drive
/// requests for `drive`, `meet` and one shared drive, and 3 for `drive` and `meet` alone, within
/// the 5 a fetch may make every 15 minutes on 500 requests a day.
#[test]
fn with_nothing_new_a_fetch_lists_each_stream_once_and_reads_nothing() -> Result<()> {
    let shared_file = with(
        document_at(
            "1SharedPlanExample0000000000",
            "Shared plan",
            "2026-10-25T17:40:00Z",
        ),
        json!({"sharedDriveId": DRIVE}),
    );
    let notes = document_at(
        NOTES,
        "Weekly sync - Notes by Gemini",
        "2026-10-25T17:20:00Z",
    );
    let plan = document_at(PLAN, "Quarterly plan", "2026-10-25T17:10:00Z");
    let mut listings = meet_listings(vec![notes]);
    listings.push((format!("'{DRIVE}' in ancestors"), vec![shared_file]));
    listings.push(("modifiedTime >".to_owned(), vec![plan]));
    let seen = |item: &str| format!("2026-10-25T17:45:00Z;{item}");
    for (config, calls) in [
        (
            json!({"shared_drives": [DRIVE], "exclude_emails": ["outside@partner.example"]}),
            4,
        ),
        (json!({}), 3),
    ] {
        let api = FakeDriveApi {
            listings: listings.clone(),
            ..FakeDriveApi::default()
        };
        let mut request = request(config, None)?;
        request.cursors = BTreeMap::from([
            (
                STREAM_DRIVE.to_owned(),
                seen(&format!("{PLAN}@2026-10-25T17:10:00Z")),
            ),
            (
                STREAM_MEET.to_owned(),
                seen(&format!("{NOTES}@2026-10-25T17:20:00Z")),
            ),
            (
                shared(),
                seen("1SharedPlanExample0000000000@2026-10-25T17:40:00Z"),
            ),
        ]);
        let messages = run_fetch(&api, &request)?;

        assert_eq!(pointers(&messages), Vec::<String>::new());
        let made = api.calls.borrow().clone();
        assert!(
            made.iter().all(|call| call.starts_with("search ")),
            "{made:?}"
        );
        assert_eq!(made.len(), calls, "{made:?}");
    }
    Ok(())
}
