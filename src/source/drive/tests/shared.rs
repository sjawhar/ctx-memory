//! Shared drives the configuration follows, each on its own stream.

use super::fixtures::*;

/// The shared drive the configuration follows in these tests.
const DRIVE: &str = "0AEXAMPLEDRIVE";

fn stream() -> String {
    format!("shared-drive:{DRIVE}")
}

/// What lists everything under `drive`.
fn under(drive: &str) -> String {
    format!("'{drive}' in ancestors")
}

/// A document of the shared drive `drive`, as `search_files` gives one.
fn document_in(id: &str, title: &str, drive: &str) -> Value {
    document_in_at(id, title, drive, "2026-10-25T17:00:00Z")
}

/// The same document, changed at `modified`.
fn document_in_at(id: &str, title: &str, drive: &str, modified: &str) -> Value {
    with(
        document_at(id, title, modified),
        json!({ "sharedDriveId": drive }),
    )
}

#[test]
fn the_hello_names_one_stream_per_shared_drive() -> Result<()> {
    let request = request(json!({"shared_drives": [DRIVE]}), None)?;
    let config = parse_config(&request.config)?;

    let mut messages = Vec::new();
    emit_fetch_hello(&request, &config, &mut |message| {
        messages.push(message);
        Ok(())
    })?;

    let [Message::Hello { streams, .. }] = messages.as_slice() else {
        bail!("the hello is one message, not {messages:?}");
    };
    assert_eq!(
        streams,
        &[STREAM_DRIVE.to_owned(), STREAM_MEET.to_owned(), stream()]
    );
    Ok(())
}

/// A shared drive's stream lists everything under the drive, by time from an hour before its
/// cursor, and names its own cursor.
#[test]
fn a_shared_drive_is_listed_through_its_ancestors() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            under(DRIVE),
            vec![document_in(
                "doc-transcript",
                "Orchard planning session",
                DRIVE,
            )],
        )],
        texts: texts(&[("doc-transcript", "the session as it was spoken")]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
        Some((&stream(), "2026-10-25T16:00:00Z;")),
    )?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(
        api.searches(),
        [format!(
            "{} and modifiedTime > '2026-10-25T15:00:00Z' and trashed = false{NO_REFERENCES}",
            under(DRIVE)
        )]
    );
    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("stored {:?}, want one record", pointers(&messages));
    };
    assert_eq!(record.pointer, "drive:doc-transcript");
    assert_eq!(record.stream, stream());
    assert_eq!(record.text, "the session as it was spoken");
    assert_eq!(
        record.raw.get("sharedDriveId").and_then(Value::as_str),
        Some(DRIVE)
    );
    assert_eq!(
        stream_cursor(&messages, &stream()),
        Some("2026-10-25T18:00:00Z;doc-transcript@2026-10-25T17:00:00Z".to_owned())
    );
    Ok(())
}

/// A drive the configuration names twice is one stream, read once: a stream ended twice fails
/// the whole Drive fetch (`Session::accept`).
#[test]
fn a_shared_drive_named_twice_is_one_stream_read_once() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![(
            under(DRIVE),
            vec![document_in(
                "doc-transcript",
                "Orchard planning session",
                DRIVE,
            )],
        )],
        texts: texts(&[("doc-transcript", "the session as it was spoken")]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"changes": false, "meet": false, "shared_drives": [DRIVE, DRIVE]}),
        None,
    )?;
    let messages = run_fetch(&api, &request)?;

    let Some(Message::Hello { streams, .. }) = messages.first() else {
        bail!("the fetch did not start with its hello: {messages:?}");
    };
    assert_eq!(streams, &[stream()]);
    let ends = messages
        .iter()
        .filter(|message| matches!(message, Message::StreamEnd { stream: ended, .. } if *ended == stream()))
        .count();
    assert_eq!(ends, 1, "{messages:?}");
    assert_eq!(api.searches().len(), 1);
    assert_eq!(pointers(&messages), ["drive:doc-transcript".to_owned()]);
    Ok(())
}

/// The `drive` stream, whose listing names a followed shared drive's file too, leaves it to the
/// drive's own stream, which stored it for the window, and names it as seen.
#[test]
fn the_drive_stream_leaves_a_followed_shared_drives_file_to_its_own_stream() -> Result<()> {
    let api = FakeDriveApi {
        listings: vec![
            (
                under(DRIVE),
                vec![document_in("doc-shared", "Shared plan", DRIVE)],
            ),
            (
                "modifiedTime >".to_owned(),
                vec![
                    document_in("doc-shared", "Shared plan", DRIVE),
                    document("doc-own", "My plan"),
                ],
            ),
        ],
        texts: texts(&[("doc-shared", "shared words"), ("doc-own", "my words")]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false, "shared_drives": [DRIVE]}), None)?;
    let messages = run_fetch(&api, &request)?;

    let stored = records(&messages);
    assert_eq!(stored.len(), 2, "{stored:?}");
    for (pointer, wanted_stream) in [
        ("drive:doc-shared", stream()),
        ("drive:doc-own", STREAM_DRIVE.to_owned()),
    ] {
        let matching = stored
            .iter()
            .filter(|record| record.pointer == pointer)
            .collect::<Vec<_>>();
        let [record] = matching.as_slice() else {
            bail!("expected one copy of {pointer}: {stored:?}");
        };
        assert_eq!(record.stream, wanted_stream);
    }
    assert_eq!(
        api.calls
            .borrow()
            .iter()
            .filter(|call| **call == "read doc-shared")
            .count(),
        1
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE).as_deref(),
        Some("2026-10-25T18:00:00Z;doc-own@2026-10-25T17:00:00Z,doc-shared@2026-10-25T17:00:00Z")
    );
    assert_eq!(
        stream_cursor(&messages, &stream()).as_deref(),
        Some("2026-10-25T18:00:00Z;doc-shared@2026-10-25T17:00:00Z")
    );
    Ok(())
}

/// Control: with no key configured, the same file is stored.
#[test]
fn a_shared_drive_file_that_names_an_excluded_key_is_withheld() -> Result<()> {
    for excluded in [true, false] {
        let api = FakeDriveApi {
            listings: vec![(
                under(DRIVE),
                vec![document_in("doc-rollout", "SYNTH-12 rollout", DRIVE)],
            )],
            texts: texts(&[("doc-rollout", "the rollout")]),
            ..FakeDriveApi::default()
        };
        let mut config = json!({"changes": false, "meet": false, "shared_drives": [DRIVE]});
        if excluded {
            config = with(config, json!({"exclude_keys": ["SYNTH"]}));
        }
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request(config, None)?)?;
        let logged = crate::source::content_net::tests::take_logged();

        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert_eq!(
                logged,
                [
                    r#"{"event":"withheld","reason":"private-content-net","key":"SYNTH","pointer":"drive:doc-rollout"}"#
                ]
            );
        } else {
            assert_eq!(pointers(&messages), ["drive:doc-rollout".to_owned()]);
            assert!(logged.is_empty(), "{logged:?}");
        }
    }
    Ok(())
}

/// A shared drive whose read fails ends its own stream with no cursor; another drive's stream
/// reads on and names its cursor, and the `drive` stream, which names the failed drive's file
/// too, reads it, since no stream stored it.
#[test]
fn a_failed_shared_drive_leaves_other_streams_reading() -> Result<()> {
    let other = "0BEXAMPLEDRIVE";
    let api = FakeDriveApi {
        listings: vec![
            (
                under(DRIVE),
                vec![document_in("doc-failed", "First plan", DRIVE)],
            ),
            (
                under(other),
                vec![document_in("doc-ok", "Second plan", other)],
            ),
            (
                "modifiedTime >".to_owned(),
                vec![document_in("doc-queued", "Queued plan", DRIVE)],
            ),
        ],
        texts: texts(&[("doc-ok", "second words"), ("doc-queued", "queued words")]),
        failed: BTreeMap::from([("doc-failed".to_owned(), "a server error".to_owned())]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"meet": false, "shared_drives": [DRIVE, other]}),
        None,
    )?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(pointers(&messages), ["drive:doc-ok", "drive:doc-queued"]);
    assert!(
        stream_error(&messages, &stream()).is_some_and(|error| error.contains("a server error")),
        "{messages:?}"
    );
    assert_eq!(
        stream_cursor(&messages, &format!("shared-drive:{other}")).as_deref(),
        Some("2026-10-25T18:00:00Z;doc-ok@2026-10-25T17:00:00Z")
    );
    let queued = records(&messages)
        .into_iter()
        .find(|record| record.pointer == "drive:doc-queued")
        .context("the queued file is stored")?;
    assert_eq!(queued.stream, STREAM_DRIVE);
    Ok(())
}

#[test]
fn shared_drives_refuses_an_id_that_is_not_one() -> Result<()> {
    let error = parse_config(&json!({"shared_drives": ["a b"]}))
        .err()
        .context("an id that is not a shared drive's must be refused")?;
    let error = format!("{error:#}");
    assert!(
        error.contains("shared_drives") && error.contains("a b"),
        "{error}"
    );
    parse_config(&json!({"shared_drives": [DRIVE]}))?;
    Ok(())
}

/// When streams list a file at different revisions, the fetch stores the newest once: an older
/// Meet copy or an older shared-drive copy does not hide a newer revision another stream lists,
/// and each stream names as seen the revision it listed in the hour before the window end, which
/// the Meet copy, older than that hour, is not.
#[test]
fn the_newest_revision_any_stream_lists_is_stored_once() -> Result<()> {
    for newest_on_user in [false, true] {
        let mut listings = meet_listings(vec![document_in_at(
            "doc-revised",
            "Earlier notes",
            DRIVE,
            "2026-10-25T16:30:00Z",
        )]);
        listings.push((
            under(DRIVE),
            vec![document_in_at(
                "doc-revised",
                "Revised notes",
                DRIVE,
                "2026-10-25T17:30:00Z",
            )],
        ));
        listings.push((
            "modifiedTime >".to_owned(),
            vec![document_in_at(
                "doc-revised",
                "Latest user notes",
                DRIVE,
                "2026-10-25T17:45:00Z",
            )],
        ));
        let api = FakeDriveApi {
            listings,
            texts: texts(&[("doc-revised", "the notes")]),
            ..FakeDriveApi::default()
        };
        let request = request(
            json!({"changes": newest_on_user, "shared_drives": [DRIVE]}),
            None,
        )?;
        let messages = run_fetch(&api, &request)?;

        let stored = records(&messages);
        let [record] = stored.as_slice() else {
            bail!("one latest revision must be stored, not {messages:?}");
        };
        let (title, owner, modified) = if newest_on_user {
            (
                "Latest user notes",
                STREAM_DRIVE.to_owned(),
                "2026-10-25T17:45:00Z",
            )
        } else {
            ("Revised notes", stream(), "2026-10-25T17:30:00Z")
        };
        assert_eq!(record.title.as_deref(), Some(title), "{messages:?}");
        assert_eq!(record.stream, owner);
        assert_eq!(record.raw.get("modifiedTime"), Some(&json!(modified)));
        assert_eq!(
            stream_cursor(&messages, &stream()).as_deref(),
            Some("2026-10-25T18:00:00Z;doc-revised@2026-10-25T17:30:00Z")
        );
        assert_eq!(
            stream_cursor(&messages, STREAM_MEET).as_deref(),
            Some("2026-10-25T18:00:00Z;")
        );
        assert_eq!(
            stream_cursor(&messages, STREAM_DRIVE),
            newest_on_user
                .then(|| "2026-10-25T18:00:00Z;doc-revised@2026-10-25T17:45:00Z".to_owned())
        );
    }
    Ok(())
}

#[test]
fn a_withheld_shared_drive_revision_is_read_and_logged_once() -> Result<()> {
    for excluded in [true, false] {
        let file = document_in("doc-secret", "Quarterly plan", DRIVE);
        let api = FakeDriveApi {
            listings: vec![
                (under(DRIVE), vec![file.clone()]),
                ("modifiedTime >".to_owned(), vec![file]),
            ],
            texts: texts(&[("doc-secret", "the rollout of SYNTH-12")]),
            ..FakeDriveApi::default()
        };
        let config = if excluded {
            json!({"meet": false, "shared_drives": [DRIVE], "exclude_keys": ["SYNTH"]})
        } else {
            json!({"meet": false, "shared_drives": [DRIVE]})
        };
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request(config, None)?)?;
        let logged = crate::source::content_net::tests::take_logged();
        let reads = api
            .calls
            .borrow()
            .iter()
            .filter(|call| **call == "read doc-secret")
            .count();
        assert_eq!(reads, 1, "excluded {excluded}: {:?}", api.calls.borrow());
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert_eq!(logged.len(), 1, "withheld twice: {logged:?}");
        } else {
            assert_eq!(pointers(&messages), ["drive:doc-secret"], "control");
            assert!(logged.is_empty(), "control: {logged:?}");
        }
    }
    Ok(())
}
