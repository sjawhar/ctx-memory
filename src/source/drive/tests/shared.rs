//! Shared drives the configuration follows, each on its own stream.

use super::fixtures::*;

/// The shared drive the configuration follows in these tests.
const DRIVE: &str = "0AEXAMPLEDRIVE";

fn stream() -> String {
    format!("shared-drive:{DRIVE}")
}

/// A document of the shared drive `drive`, as its listing and its changes feed give one.
fn document_in(id: &str, name: &str, drive: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": "2026-10-25T17:00:00Z",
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
                files: vec![document_in("doc-transcript", "Ghost Wispr session", DRIVE)],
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

    let stored = records(&messages)
        .into_iter()
        .filter(|record| record.stream == STREAM_CHANGES)
        .map(|record| record.pointer)
        .collect::<Vec<_>>();
    assert_eq!(stored, ["drive:doc-own".to_owned()]);
    assert!(
        !pointers(&messages).contains(&"drive:doc-shared".to_owned()),
        "{:?}",
        pointers(&messages)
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
