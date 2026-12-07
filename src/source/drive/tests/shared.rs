//! Shared drives the configuration follows, each on its own stream.

use super::fixtures::*;

/// The shared drive the configuration follows in these tests.
const DRIVE: &str = "0AEXAMPLEDRIVE";

fn stream() -> String {
    format!("shared-drive:{DRIVE}")
}

/// A document of the shared drive `drive`, as its listing and its changes feed give one.
fn document_in(id: &str, name: &str, drive: &str) -> Value {
    document_in_at(id, name, drive, "2026-10-25T17:00:00Z")
}

/// The same document, changed at `modified`.
fn document_in_at(id: &str, name: &str, drive: &str, modified: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": modified,
        "webViewLink": format!("https://docs.google.com/document/d/{id}"),
        "lastModifyingUser": {"displayName": "Ada Lovelace"},
        "driveId": drive,
    })
}

fn pointers(messages: &[Message]) -> Vec<String> {
    let mut stored = records(messages)
        .into_iter()
        .map(|record| record.pointer)
        .collect::<Vec<_>>();
    stored.sort();
    stored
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
        &[STREAM_CHANGES.to_owned(), STREAM_MEET.to_owned(), stream()]
    );
    Ok(())
}

#[test]
fn a_shared_drive_is_followed_through_its_own_changes_feed() -> Result<()> {
    let api = FakeDriveApi {
        pages: BTreeMap::from([(
            format!("drive={DRIVE} tok-5"),
            Changes {
                files: vec![document_in(
                    "doc-transcript",
                    "Orchard planning session",
                    DRIVE,
                )],
                next_page_token: "tok-6".to_owned(),
                more: false,
            },
        )]),
        exports: BTreeMap::from([(
            "doc-transcript".to_owned(),
            ("the session as it was spoken".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let cursor = stream();
    let request = request(
        json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
        Some((&cursor, "tok-5@2026-10-25T16:00:00Z")),
    )?;

    let messages = run_fetch(&api, &request)?;

    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("stored {:?}, want one record", pointers(&messages));
    };
    assert_eq!(record.pointer, "drive:doc-transcript");
    assert_eq!(record.stream, stream());
    assert!(
        record.text.contains("the session as it was spoken"),
        "{}",
        record.text
    );
    assert!(
        api.calls
            .borrow()
            .iter()
            .any(|call| call == &format!("changes drive={DRIVE} tok-5")),
        "{:?}",
        api.calls.borrow()
    );
    assert_eq!(
        stream_cursor(&messages, &stream()),
        Some("tok-6@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// A drive the configuration names twice is one stream, read once: a stream ended twice fails
/// the whole Drive fetch (`Session::accept`).
#[test]
fn a_shared_drive_named_twice_is_one_stream_read_once() -> Result<()> {
    let api = FakeDriveApi {
        pages: BTreeMap::from([(
            format!("drive={DRIVE} tok-5"),
            Changes {
                files: vec![document_in(
                    "doc-transcript",
                    "Orchard planning session",
                    DRIVE,
                )],
                next_page_token: "tok-6".to_owned(),
                more: false,
            },
        )]),
        exports: BTreeMap::from([(
            "doc-transcript".to_owned(),
            ("the session as it was spoken".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let cursor = stream();
    let request = request(
        json!({"changes": false, "meet": false, "shared_drives": [DRIVE, DRIVE]}),
        Some((&cursor, "tok-5@2026-10-25T16:00:00Z")),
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
    assert_eq!(pointers(&messages), ["drive:doc-transcript".to_owned()]);
    Ok(())
}

#[test]
fn a_shared_drives_first_fetch_takes_its_start_token_and_lists_it_by_time() -> Result<()> {
    let api = FakeDriveApi {
        start_page_token: "tok-1".to_owned(),
        drive_files: vec![(
            DRIVE.to_owned(),
            "modifiedTime >".to_owned(),
            vec![document_in("doc-notes", "Recon notes", DRIVE)],
        )],
        exports: BTreeMap::from([("doc-notes".to_owned(), ("what we found".to_owned(), false))]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
        None,
    )?;

    let messages = run_fetch(&api, &request)?;

    let calls = api.calls.borrow().clone();
    assert!(
        calls
            .iter()
            .any(|call| call == &format!("start_page_token drive={DRIVE}")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with(&format!("files drive={DRIVE} modifiedTime >"))),
        "{calls:?}"
    );
    assert_eq!(pointers(&messages), ["drive:doc-notes".to_owned()]);
    assert_eq!(
        stream_cursor(&messages, &stream()),
        Some("tok-1@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn the_user_feed_leaves_a_followed_shared_drives_file_to_its_own_stream() -> Result<()> {
    let api = FakeDriveApi {
        start_page_token: "shared-start".to_owned(),
        drive_files: vec![(
            DRIVE.to_owned(),
            "modifiedTime >".to_owned(),
            vec![document_in("doc-shared", "Shared plan", DRIVE)],
        )],
        changes: Changes {
            files: vec![
                document_in("doc-shared", "Shared plan", DRIVE),
                document("doc-own", "My plan"),
            ],
            next_page_token: "token-2".to_owned(),
            more: false,
        },
        exports: BTreeMap::from([
            ("doc-shared".to_owned(), ("shared words".to_owned(), false)),
            ("doc-own".to_owned(), ("my words".to_owned(), false)),
        ]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"meet": false, "shared_drives": [DRIVE]}),
        Some((STREAM_CHANGES, "token-1")),
    )?;

    let messages = run_fetch(&api, &request)?;

    let stored = records(&messages);
    assert_eq!(stored.len(), 2, "{stored:?}");
    for (pointer, wanted_stream) in [
        ("drive:doc-shared", stream()),
        ("drive:doc-own", STREAM_CHANGES.to_owned()),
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
        stream_cursor(&messages, STREAM_CHANGES).as_deref(),
        Some("token-2@2026-10-25T18:00:00Z")
    );
    assert_eq!(
        stream_cursor(&messages, &stream()).as_deref(),
        Some("shared-start@2026-10-25T18:00:00Z")
    );
    Ok(())
}

/// Control: with no key configured, the same file is stored.
#[test]
fn a_shared_drive_file_that_names_an_excluded_key_is_withheld() -> Result<()> {
    for excluded in [true, false] {
        let api = FakeDriveApi {
            pages: BTreeMap::from([(
                format!("drive={DRIVE} tok-5"),
                Changes {
                    files: vec![document_in("doc-rollout", "SYNTH-12 rollout", DRIVE)],
                    next_page_token: "tok-6".to_owned(),
                    more: false,
                },
            )]),
            exports: BTreeMap::from([(
                "doc-rollout".to_owned(),
                ("the rollout".to_owned(), false),
            )]),
            ..FakeDriveApi::default()
        };
        let mut config = json!({"changes": false, "meet": false, "shared_drives": [DRIVE]});
        if excluded {
            if let Some(fields) = config.as_object_mut() {
                fields.insert("exclude_keys".to_owned(), json!(["SYNTH"]));
            }
        }
        let cursor = stream();
        let request = request(config, Some((&cursor, "tok-5@2026-10-25T16:00:00Z")))?;

        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request)?;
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

#[test]
fn enabling_a_shared_drive_keeps_queued_changes_older_than_its_backfill() -> Result<()> {
    let queued = document_in_at(
        "doc-queued",
        "An earlier plan",
        DRIVE,
        "2026-10-20T17:00:00Z",
    );
    let api = FakeDriveApi {
        start_page_token: "shared-start".to_owned(),
        changes: Changes {
            files: vec![queued],
            next_page_token: "user-next".to_owned(),
            more: false,
        },
        exports: BTreeMap::from([("doc-queued".to_owned(), ("queued words".to_owned(), false))]),
        ..FakeDriveApi::default()
    };
    let request = request(
        json!({"meet": false, "shared_drives": [DRIVE]}),
        Some((STREAM_CHANGES, "user-old@2026-10-19T18:00:00Z")),
    )?;
    let messages = run_fetch(&api, &request)?;
    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("expected the queued document: {messages:?}");
    };
    assert_eq!(record.pointer, "drive:doc-queued");
    assert_eq!(record.stream, STREAM_CHANGES);
    assert_eq!(
        stream_cursor(&messages, STREAM_CHANGES).as_deref(),
        Some("user-next@2026-10-25T18:00:00Z")
    );
    assert_eq!(
        stream_cursor(&messages, &stream()).as_deref(),
        Some("shared-start@2026-10-25T18:00:00Z")
    );
    Ok(())
}

#[test]
fn a_shared_drive_keeps_a_transcript_the_user_corpus_did_not_list() -> Result<()> {
    let mut transcript = document_in("doc-unaccessed", "Orchard discussion", DRIVE);
    transcript
        .as_object_mut()
        .context("the transcript is an object")?
        .insert("parents".to_owned(), json!(["meeting-folder"]));
    let api = FakeDriveApi {
        start_page_token: "shared-start".to_owned(),
        files: vec![
            (
                "name =".to_owned(),
                vec![json!({
                    "id": "meet-root", "mimeType": "application/vnd.google-apps.folder"
                })],
            ),
            (
                "'meet-root' in parents".to_owned(),
                vec![json!({
                    "id": "meeting-folder", "mimeType": "application/vnd.google-apps.folder"
                })],
            ),
        ],
        drive_files: vec![(
            DRIVE.to_owned(),
            "modifiedTime >".to_owned(),
            vec![transcript],
        )],
        exports: BTreeMap::from([(
            "doc-unaccessed".to_owned(),
            ("the whole discussion".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"changes": false, "shared_drives": [DRIVE]}), None)?;
    let messages = run_fetch(&api, &request)?;
    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("expected the shared transcript: {messages:?}");
    };
    assert_eq!(record.pointer, "drive:doc-unaccessed");
    assert_eq!(record.stream, stream());
    assert_eq!(
        stream_cursor(&messages, &stream()).as_deref(),
        Some("shared-start@2026-10-25T18:00:00Z")
    );
    Ok(())
}

/// A Meet artifact changed after the window ends is a context record: this window does not
/// store that change, so the drive's feed holds its cursor at it instead of taking the Meet
/// copy for the whole file.
#[test]
fn a_meet_artifact_changed_after_the_window_holds_the_shared_drives_cursor() -> Result<()> {
    let late = document_in_at(
        "doc-late",
        "Orchard retrospective",
        DRIVE,
        "2026-10-25T18:30:00Z",
    );
    let mut api = FakeDriveApi {
        files: vec![
            (
                "name =".to_owned(),
                vec![json!({
                    "id": "meet-root", "mimeType": "application/vnd.google-apps.folder"
                })],
            ),
            (
                "'meet-root' in parents".to_owned(),
                vec![json!({
                    "id": "meeting-folder", "mimeType": "application/vnd.google-apps.folder"
                })],
            ),
            ("'meeting-folder' in parents".to_owned(), vec![late.clone()]),
        ],
        pages: BTreeMap::from([(
            format!("drive={DRIVE} tok-5"),
            Changes {
                files: vec![late],
                next_page_token: "tok-6".to_owned(),
                more: false,
            },
        )]),
        exports: BTreeMap::from([(
            "doc-late".to_owned(),
            ("what the meeting settled".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let cursor = stream();
    let mut request = request(
        json!({"changes": false, "shared_drives": [DRIVE]}),
        Some((&cursor, "tok-5@2026-10-25T16:00:00Z")),
    )?;

    let messages = run_fetch(&api, &request)?;

    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("stored {:?}, want the Meet copy alone", pointers(&messages));
    };
    assert_eq!(record.pointer, "drive:doc-late");
    assert_eq!(record.stream, STREAM_MEET);
    assert!(
        record.context,
        "the artifact changed after the window ended"
    );
    assert_eq!(
        stream_cursor(&messages, &stream()).as_deref(),
        Some("tok-5@2026-10-25T16:00:00Z"),
        "the shared feed must hold its cursor at the page naming the change"
    );
    assert!(
        warnings(&messages)
            .iter()
            .any(|warning| warning.contains("changed after the window ended")),
        "{:?}",
        warnings(&messages)
    );
    api.files.clear();
    request.window_end += chrono::Duration::hours(1);
    request.cursors.insert(
        cursor.clone(),
        stream_cursor(&messages, &cursor).context("the held shared cursor")?,
    );
    let next = run_fetch(&api, &request)?;
    let stored = records(&next);
    let [record] = stored.as_slice() else {
        bail!("expected the held artifact alone: {next:?}");
    };
    assert_eq!(record.pointer, "drive:doc-late");
    assert_eq!(record.stream, cursor);
    assert!(!record.context);
    assert_eq!(
        stream_cursor(&next, &cursor).as_deref(),
        Some("tok-6@2026-10-25T19:00:00Z")
    );
    Ok(())
}

#[test]
fn a_failed_shared_drive_does_not_advance_or_stop_another_drives_cursor() -> Result<()> {
    let other = "0BEXAMPLEDRIVE";
    for recover in [true, false] {
        let api = FakeDriveApi {
            pages: BTreeMap::from([
                (
                    format!("drive={DRIVE} first-old"),
                    Changes {
                        files: vec![document_in("doc-failed", "First plan", DRIVE)],
                        next_page_token: "first-next".to_owned(),
                        more: false,
                    },
                ),
                (
                    format!("drive={other} second-old"),
                    Changes {
                        files: vec![document_in("doc-ok", "Second plan", other)],
                        next_page_token: "second-next".to_owned(),
                        more: false,
                    },
                ),
            ]),
            refused_tokens: if recover {
                BTreeSet::from([format!("drive={DRIVE} first-old")])
            } else {
                BTreeSet::new()
            },
            start_page_token: "first-recovered".to_owned(),
            drive_files: vec![(
                DRIVE.to_owned(),
                "modifiedTime >".to_owned(),
                vec![document_in("doc-failed", "First plan", DRIVE)],
            )],
            failed: BTreeMap::from([("doc-failed".to_owned(), "export unavailable".to_owned())]),
            exports: BTreeMap::from([("doc-ok".to_owned(), ("second words".to_owned(), false))]),
            ..FakeDriveApi::default()
        };
        let mut request = request(
            json!({"changes": false, "meet": false, "shared_drives": [DRIVE, other]}),
            None,
        )?;
        request.cursors = BTreeMap::from([
            (stream(), "first-old@2026-10-25T16:00:00Z".to_owned()),
            (
                format!("shared-drive:{other}"),
                "second-old@2026-10-25T15:00:00Z".to_owned(),
            ),
        ]);
        let messages = run_fetch(&api, &request)?;
        assert_eq!(pointers(&messages), ["drive:doc-ok"]);
        assert_eq!(stream_cursor(&messages, &stream()), None);
        assert!(messages.iter().any(|message| matches!(
            message, Message::StreamEnd { stream: ended, status: StreamStatus::Error, cursor: None, .. }
                if ended == &stream()
        )), "{messages:?}");
        assert_eq!(
            stream_cursor(&messages, &format!("shared-drive:{other}")).as_deref(),
            Some("second-next@2026-10-25T18:00:00Z")
        );
        let calls = api.calls.borrow();
        assert!(
            calls.contains(&format!("changes drive={DRIVE} first-old")),
            "{calls:?}"
        );
        assert!(
            calls.contains(&format!("changes drive={other} second-old")),
            "{calls:?}"
        );
        if recover {
            assert!(
                calls.contains(&format!("start_page_token drive={DRIVE}")),
                "{calls:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_failed_shared_drive_leaves_its_queued_user_feed_file_readable() -> Result<()> {
    let api = FakeDriveApi {
        changes: Changes {
            files: vec![document_in("doc-queued", "Queued plan", DRIVE)],
            next_page_token: "user-next".to_owned(),
            more: false,
        },
        refused_tokens: BTreeSet::from([format!("drive={DRIVE} lost")]),
        exports: BTreeMap::from([("doc-queued".to_owned(), ("queued words".to_owned(), false))]),
        ..FakeDriveApi::default()
    };
    let mut request = request(
        json!({"meet": false, "shared_drives": [DRIVE]}),
        Some((STREAM_CHANGES, "user-old")),
    )?;
    request.cursors.insert(stream(), "lost".to_owned());
    let messages = run_fetch(&api, &request)?;
    assert_eq!(pointers(&messages), ["drive:doc-queued"]);
    assert_eq!(
        records(&messages)
            .first()
            .context("the queued file is stored")?
            .stream,
        STREAM_CHANGES
    );
    assert_eq!(stream_cursor(&messages, &stream()), None);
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

fn assert_older_meet_copy_does_not_hide_a_newer_revision(listing: bool) -> Result<()> {
    let old = document_in("doc-revised", "Orchard notes", DRIVE);
    let newer = document_in_at(
        "doc-revised",
        "Orchard notes revised",
        DRIVE,
        "2026-10-25T18:30:00Z",
    );
    let mut api = FakeDriveApi {
        start_page_token: "shared-start".to_owned(),
        files: vec![
            (
                "name =".to_owned(),
                vec![json!({
                    "id": "meet-root", "mimeType": "application/vnd.google-apps.folder"
                })],
            ),
            ("'meet-root' in parents".to_owned(), vec![old]),
        ],
        drive_files: vec![(
            DRIVE.to_owned(),
            "modifiedTime >".to_owned(),
            vec![newer.clone()],
        )],
        pages: BTreeMap::from([(
            format!("drive={DRIVE} tok-5"),
            Changes {
                files: vec![newer],
                next_page_token: "tok-6".to_owned(),
                more: false,
            },
        )]),
        exports: BTreeMap::from([(
            "doc-revised".to_owned(),
            ("earlier notes".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let cursor = stream();
    let mut request = request(
        json!({"changes": false, "shared_drives": [DRIVE]}),
        (!listing).then_some((cursor.as_str(), "tok-5@2026-10-25T16:00:00Z")),
    )?;
    let first = run_fetch(&api, &request)?;
    let stored = records(&first);
    let [record] = stored.as_slice() else {
        bail!("expected only the older Meet copy: {first:?}");
    };
    assert_eq!(record.stream, STREAM_MEET);
    assert_eq!(record.text, "earlier notes");
    assert_eq!(record.ts, request.window_end - chrono::Duration::hours(1));
    assert!(!record.context);
    let held = if listing {
        "2026-10-25T18:00:00Z#shared-start"
    } else {
        "tok-5@2026-10-25T16:00:00Z"
    };
    assert_eq!(stream_cursor(&first, &cursor).as_deref(), Some(held));

    api.files.clear();
    api.exports.insert(
        "doc-revised".to_owned(),
        ("revised notes".to_owned(), false),
    );
    request.window_end += chrono::Duration::hours(1);
    request.cursors.insert(cursor.clone(), held.to_owned());
    let next = run_fetch(&api, &request)?;
    let stored = records(&next);
    let [record] = stored.as_slice() else {
        bail!("expected only the newer shared copy: {next:?}");
    };
    assert_eq!(record.pointer, "drive:doc-revised");
    assert_eq!(record.stream, cursor);
    assert_eq!(record.text, "revised notes");
    assert_eq!(record.title.as_deref(), Some("Orchard notes revised"));
    assert_eq!(
        record.ts,
        request.window_end - chrono::Duration::minutes(30)
    );
    assert!(!record.context);
    let advanced = if listing { "shared-start" } else { "tok-6" };
    assert_eq!(
        stream_cursor(&next, &cursor),
        Some(format!("{advanced}@2026-10-25T19:00:00Z")),
    );
    Ok(())
}

#[test]
fn an_older_meet_copy_does_not_hide_a_newer_feed_revision() -> Result<()> {
    assert_older_meet_copy_does_not_hide_a_newer_revision(false)
}

#[test]
fn an_older_meet_copy_does_not_hide_a_newer_listing_revision() -> Result<()> {
    assert_older_meet_copy_does_not_hide_a_newer_revision(true)
}

#[test]
fn a_newer_in_window_revision_replaces_older_cross_stream_coverage() -> Result<()> {
    for (listing, newest_on_user) in [(false, false), (true, false), (false, true), (true, true)] {
        let older = document_in_at(
            "doc-revised",
            "Earlier notes",
            DRIVE,
            "2026-10-25T16:30:00Z",
        );
        let newer = document_in_at(
            "doc-revised",
            "Revised notes",
            DRIVE,
            "2026-10-25T17:30:00Z",
        );
        let api = FakeDriveApi {
            changes: Changes {
                files: vec![document_in_at(
                    "doc-revised",
                    "Latest user notes",
                    DRIVE,
                    "2026-10-25T17:45:00Z",
                )],
                next_page_token: "user-next".to_owned(),
                more: false,
            },
            start_page_token: "shared-start".to_owned(),
            files: vec![
                (
                    "name =".to_owned(),
                    vec![json!({
                        "id": "meet-root", "mimeType": "application/vnd.google-apps.folder"
                    })],
                ),
                ("'meet-root' in parents".to_owned(), vec![older]),
            ],
            drive_files: vec![(
                DRIVE.to_owned(),
                "modifiedTime >".to_owned(),
                vec![newer.clone()],
            )],
            pages: BTreeMap::from([(
                format!("drive={DRIVE} tok-5"),
                Changes {
                    files: vec![newer],
                    next_page_token: "tok-6".to_owned(),
                    more: false,
                },
            )]),
            exports: BTreeMap::from([("doc-revised".to_owned(), ("the notes".to_owned(), false))]),
            ..FakeDriveApi::default()
        };
        let cursor = stream();
        let mut request = request(
            json!({"changes": newest_on_user, "shared_drives": [DRIVE]}),
            (!listing).then_some((cursor.as_str(), "tok-5@2026-10-25T16:00:00Z")),
        )?;
        request.cursors.insert(
            STREAM_CHANGES.to_owned(),
            "user-old@2026-10-25T16:00:00Z".to_owned(),
        );
        let messages = run_fetch(&api, &request)?;
        let stored = records(&messages);
        let [record] = stored.as_slice() else {
            bail!("one latest revision must be stored, not {messages:?}");
        };
        let (title, owner, modified) = if newest_on_user {
            ("Latest user notes", STREAM_CHANGES, "2026-10-25T17:45:00Z")
        } else {
            ("Revised notes", cursor.as_str(), "2026-10-25T17:30:00Z")
        };
        assert_eq!(record.title.as_deref(), Some(title), "{messages:?}");
        assert_eq!(record.stream, owner);
        assert_eq!(record.raw.get("modifiedTime"), Some(&json!(modified)));
        assert!(!record.context);
        let token = if listing { "shared-start" } else { "tok-6" };
        assert_eq!(
            stream_cursor(&messages, &cursor),
            Some(format!("{token}@2026-10-25T18:00:00Z"))
        );
        if newest_on_user {
            assert_eq!(
                stream_cursor(&messages, STREAM_CHANGES).as_deref(),
                Some("user-next@2026-10-25T18:00:00Z")
            );
        }
    }
    Ok(())
}

#[test]
fn after_window_context_does_not_replace_a_stored_in_window_revision() -> Result<()> {
    let api = FakeDriveApi {
        files: vec![
            (
                "name =".to_owned(),
                vec![json!({"id": "meet-root", "mimeType": "application/vnd.google-apps.folder"})],
            ),
            (
                "'meet-root' in parents".to_owned(),
                vec![json!({"id": "meeting", "mimeType": "application/vnd.google-apps.folder"})],
            ),
            (
                "'meeting' in parents".to_owned(),
                vec![document_in_at(
                    "doc-revised",
                    "Later context",
                    DRIVE,
                    "2026-10-25T18:30:00Z",
                )],
            ),
        ],
        pages: BTreeMap::from([(
            format!("drive={DRIVE} tok-5"),
            Changes {
                files: vec![document_in("doc-revised", "Window notes", DRIVE)],
                next_page_token: "tok-6".to_owned(),
                more: false,
            },
        )]),
        exports: BTreeMap::from([("doc-revised".to_owned(), ("the notes".to_owned(), false))]),
        ..FakeDriveApi::default()
    };
    let cursor = stream();
    let request = request(
        json!({"changes": false, "shared_drives": [DRIVE]}),
        Some((&cursor, "tok-5@2026-10-25T16:00:00Z")),
    )?;
    let messages = run_fetch(&api, &request)?;
    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("one in-window copy must be stored: {messages:?}");
    };
    assert_eq!(record.title.as_deref(), Some("Window notes"));
    assert_eq!(record.stream, cursor);
    assert!(!record.context);
    assert_eq!(
        stream_cursor(&messages, &cursor).as_deref(),
        Some("tok-6@2026-10-25T18:00:00Z")
    );
    Ok(())
}

#[test]
fn a_withheld_shared_drive_revision_is_exported_and_logged_once() -> Result<()> {
    for excluded in [true, false] {
        let file = document_in("doc-secret", "Quarterly plan", DRIVE);
        let api = FakeDriveApi {
            start_page_token: "shared-start".to_owned(),
            drive_files: vec![(
                DRIVE.to_owned(),
                "modifiedTime >".to_owned(),
                vec![file.clone()],
            )],
            changes: Changes {
                files: vec![file],
                next_page_token: "user-next".to_owned(),
                more: false,
            },
            exports: BTreeMap::from([(
                "doc-secret".to_owned(),
                ("the rollout of SYNTH-12".to_owned(), false),
            )]),
            ..FakeDriveApi::default()
        };
        let config = if excluded {
            json!({"meet": false, "shared_drives": [DRIVE], "exclude_keys": ["SYNTH"]})
        } else {
            json!({"meet": false, "shared_drives": [DRIVE]})
        };
        let request = request(config, Some((STREAM_CHANGES, "user-old")))?;
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request)?;
        let logged = crate::source::content_net::tests::take_logged();
        let exports = api
            .calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with("export doc-secret"))
            .count();
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert_eq!(exports, 1, "exported twice: {:?}", api.calls.borrow());
            assert_eq!(logged.len(), 1, "withheld twice: {logged:?}");
        } else {
            assert_eq!(pointers(&messages), ["drive:doc-secret"], "control");
            assert_eq!(exports, 1, "control exported: {:?}", api.calls.borrow());
            assert!(logged.is_empty(), "control: {logged:?}");
        }
    }
    Ok(())
}
