//! Drive rendering and export tests.

use super::fixtures::*;
#[test]
fn drive_exports_doc_text() -> Result<()> {
    let api = FakeDriveApi {
        changes: Changes {
            files: vec![document("1QuarterlyPlanExample0000000", "Quarterly plan")],
            next_page_token: "token-2".to_owned(),
            ..Changes::default()
        },
        exports: BTreeMap::from([(
            "1QuarterlyPlanExample0000000".to_owned(),
            ("The plan is to ship in March.".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), Some((STREAM_CHANGES, "token-1")))?;
    let messages = run_fetch(&api, &request)?;

    let verbatim = messages.iter().find_map(|message| match message {
        Message::Hello { verbatim, .. } => Some(*verbatim),
        _ => None,
    });
    assert_eq!(verbatim, Some(true));
    let records = records(&messages);
    let record = records.first().context("the change produced a record")?;
    assert_eq!(record.text, "The plan is to ship in March.");
    assert_eq!(record.pointer, "drive:1QuarterlyPlanExample0000000");
    assert_eq!(record.title.as_deref(), Some("Quarterly plan"));
    assert_eq!(
        stream_cursor(&messages, STREAM_CHANGES),
        Some("token-2@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn drive_caps_export_at_5mb_and_warns() -> Result<()> {
    let api = FakeDriveApi {
        changes: Changes {
            files: vec![document("1BigSheetExample000000000000", "Big sheet")],
            next_page_token: "token-2".to_owned(),
            ..Changes::default()
        },
        exports: BTreeMap::from([(
            "1BigSheetExample000000000000".to_owned(),
            ("x".repeat(64), true),
        )]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), Some((STREAM_CHANGES, "token-1")))?;
    let messages = run_fetch(&api, &request)?;

    assert_eq!(
        api.export_limits.borrow().first().copied(),
        Some(5 * 1024 * 1024)
    );
    let warnings = warnings(&messages);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings.first().context("the capped export warns")?;
    assert!(
        warning.contains("1BigSheetExample000000000000"),
        "{warning}"
    );
    assert!(warning.contains("5242880"), "{warning}");
    Ok(())
}

#[test]
fn drive_skips_non_google_docs_with_warning() -> Result<()> {
    let api = FakeDriveApi {
        changes: Changes {
            files: vec![json!({
                "id": "1ContractPdfExample000000000",
                "name": "Contract.pdf",
                "mimeType": "application/pdf",
                "modifiedTime": "2026-10-25T17:00:00Z"
            })],
            next_page_token: "token-2".to_owned(),
            ..Changes::default()
        },
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), Some((STREAM_CHANGES, "token-1")))?;
    let messages = run_fetch(&api, &request)?;

    assert!(
        !api.calls
            .borrow()
            .iter()
            .any(|call| call.starts_with("export")),
        "{:?}",
        api.calls.borrow()
    );
    let warnings = warnings(&messages);
    let warning = warnings.first().context("a non-document warns")?;
    assert!(warning.contains("Contract.pdf"), "{warning}");
    assert!(warning.contains("application/pdf"), "{warning}");
    let records = records(&messages);
    let record = records
        .first()
        .context("a non-document is still recorded")?;
    assert_eq!(record.title.as_deref(), Some("Contract.pdf"));
    assert!(record.text.contains("application/pdf"), "{}", record.text);
    Ok(())
}

#[test]
fn a_document_drive_will_not_export_is_stored_as_metadata_and_moves_the_cursor() -> Result<()> {
    let api = FakeDriveApi {
        changes: Changes {
            files: vec![
                document("1RestrictedPlanExample000000", "Restricted plan"),
                document("1QuarterlyPlanExample0000000", "Quarterly plan"),
            ],
            next_page_token: "token-2".to_owned(),
            ..Changes::default()
        },
        exports: BTreeMap::from([(
            "1QuarterlyPlanExample0000000".to_owned(),
            ("The plan is to ship in March.".to_owned(), false),
        )]),
        refused: BTreeMap::from([("1RestrictedPlanExample000000".to_owned(), 403)]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"meet": false}), Some((STREAM_CHANGES, "token-1")))?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let restricted = records
        .iter()
        .find(|record| record.pointer == "drive:1RestrictedPlanExample000000")
        .context("the refused document is still recorded")?;
    assert_eq!(
        restricted.text,
        "Restricted plan (application/vnd.google-apps.document)"
    );
    assert!(records
        .iter()
        .any(|record| record.text == "The plan is to ship in March."));
    assert!(
        warnings(&messages).iter().any(|warning| {
            warning.contains("drive:1RestrictedPlanExample000000") && warning.contains("403")
        }),
        "{:?}",
        warnings(&messages)
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_CHANGES),
        Some("token-2@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

#[test]
fn an_export_refused_for_the_caller_stops_the_stream() -> Result<()> {
    // A 401 or a spent daily limit names the caller, not the file: storing every document
    // as its name would hide that, so the stream errors and its cursor stays where it was.
    let api = FakeDriveApi {
            changes: Changes {
                files: vec![document("1QuarterlyPlanExample0000000", "Quarterly plan")],
                next_page_token: "token-2".to_owned(),
                ..Changes::default()
            },
            failed: BTreeMap::from([(
                "1QuarterlyPlanExample0000000".to_owned(),
                "Google drive/v3/files/1QuarterlyPlanExample0000000/export returned 403: Daily Limit Exceeded"
                    .to_owned(),
            )]),
            ..FakeDriveApi::default()
        };
    let request = request(json!({"meet": false}), Some((STREAM_CHANGES, "token-1")))?;
    let messages = run_fetch(&api, &request)?;

    assert!(records(&messages).is_empty());
    let error = messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream,
            status: StreamStatus::Error,
            cursor: None,
            error,
            ..
        } if stream == STREAM_CHANGES => error.clone(),
        _ => None,
    });
    // The error names the file the run stopped at.
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("drive:1QuarterlyPlanExample0000000")
                && error.contains("Daily Limit Exceeded")),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn meet_transcript_goes_to_drive_meet_stream() -> Result<()> {
    let api = FakeDriveApi {
        files: vec![
            (
                "name = 'Google Meet'".to_owned(),
                vec![json!({
                    "id": "1GoogleMeetFolderExample0000",
                    "name": "Google Meet",
                    "mimeType": "application/vnd.google-apps.folder",
                    "modifiedTime": "2026-10-25T17:30:00Z"
                })],
            ),
            (
                "'1GoogleMeetFolderExample0000' in parents".to_owned(),
                vec![json!({
                    "id": "1WeeklySyncMeetingFolder0000",
                    "name": "Weekly sync - 2026/10/25 09:00 PDT",
                    "mimeType": "application/vnd.google-apps.folder",
                    "modifiedTime": "2026-10-25T17:30:00Z"
                })],
            ),
            (
                "'1WeeklySyncMeetingFolder0000' in parents".to_owned(),
                vec![document(
                    "1WeeklySyncTranscript0000000",
                    "Weekly sync - 2026/10/25 09:00 PDT - Notes by Gemini",
                )],
            ),
        ],
        exports: BTreeMap::from([(
            "1WeeklySyncTranscript0000000".to_owned(),
            ("Ada: let us ship it.".to_owned(), false),
        )]),
        ..FakeDriveApi::default()
    };
    let request = request(json!({"changes": false}), None)?;
    let messages = run_fetch(&api, &request)?;

    let records = records(&messages);
    let record = records
        .first()
        .context("the Meet folder produced a record")?;
    assert_eq!(record.stream, STREAM_MEET);
    assert_eq!(record.pointer, "drive:1WeeklySyncTranscript0000000");
    assert_eq!(record.text, "Ada: let us ship it.");
    assert_eq!(
        stream_cursor(&messages, STREAM_MEET),
        Some("2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// A transcript a meeting recorder uploads as a plain-text file, and its text.
const TRANSCRIPT: &str = "1WeeklySyncOriginalTextExampl";
const TRANSCRIPT_TEXT: &str = "Ada: we ship in March.\nGrace: agreed, March it is.";

/// A changes feed of one page that names `files`, each download in `downloads` answered with its
/// text and whether the limit cut it short.
fn feed_of(files: Vec<Value>, downloads: &[(&str, &str, bool)]) -> FakeDriveApi {
    FakeDriveApi {
        changes: Changes {
            files,
            next_page_token: "token-2".to_owned(),
            ..Changes::default()
        },
        downloads: downloads
            .iter()
            .map(|(id, text, truncated)| ((*id).to_owned(), ((*text).to_owned(), *truncated)))
            .collect(),
        ..FakeDriveApi::default()
    }
}

/// Reads the `drive` stream from `token-1`, with `settings` beside `"meet": false`.
fn fetch_feed(api: &FakeDriveApi, settings: &Value) -> Result<Vec<Message>> {
    let mut config = json!({"meet": false});
    if let (Some(config), Some(settings)) = (config.as_object_mut(), settings.as_object()) {
        config.extend(settings.clone());
    }
    run_fetch(api, &request(config, Some((STREAM_CHANGES, "token-1")))?)
}

/// Whether the run asked Drive for `id`'s content as `verb` (`export` or `download`).
fn asked(api: &FakeDriveApi, verb: &str, id: &str) -> bool {
    api.calls
        .borrow()
        .iter()
        .any(|call| call.starts_with(&format!("{verb} {id}")))
}

/// A plain-text file, such as the transcript a meeting recorder uploads, is stored as its text,
/// downloaded up to `max_export_bytes`, with no warning, and the cursor moves past it.
#[test]
fn a_text_file_is_stored_as_its_downloaded_text() -> Result<()> {
    let name = "Weekly sync 2026-10-25_original.txt";
    let api = feed_of(
        vec![uploaded(
            TRANSCRIPT,
            name,
            "text/plain",
            Some(TRANSCRIPT_TEXT.len()),
        )],
        &[(TRANSCRIPT, TRANSCRIPT_TEXT, false)],
    );
    let messages = fetch_feed(&api, &json!({}))?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.pointer, format!("drive:{TRANSCRIPT}"));
    assert_eq!(record.title.as_deref(), Some(name));
    assert_eq!(record.text, TRANSCRIPT_TEXT);
    assert_eq!(*api.download_limits.borrow(), [5 * 1024 * 1024]);
    assert!(
        !asked(&api, "export", TRANSCRIPT),
        "{:?}",
        api.calls.borrow()
    );
    assert_eq!(warnings(&messages), Vec::<String>::new());
    assert_eq!(
        stream_cursor(&messages, STREAM_CHANGES),
        Some("token-2@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// Text is told by the type Drive names, `text/plain` or `text/markdown`, or, when Drive names
/// only the generic `application/octet-stream`, by a `.txt` or `.md` name in any case. Control: a
/// generic file of another name, and a file of another type whatever its name, are stored by
/// name and type, and never downloaded.
#[test]
fn a_text_file_is_told_by_its_type_or_by_a_generic_files_name() -> Result<()> {
    for (mime, name, text) in [
        ("text/plain", "notes.txt", true),
        ("text/markdown", "summary.md", true),
        ("application/octet-stream", "summary.md", true),
        ("application/octet-stream", "NOTES.TXT", true),
        ("application/octet-stream", "recording.bin", false),
        ("application/octet-stream", "notes.txt.zip", false),
        ("application/pdf", "notes.txt", false),
    ] {
        let api = feed_of(
            vec![uploaded(TRANSCRIPT, name, mime, None)],
            &[(TRANSCRIPT, "the notes", false)],
        );
        let messages = fetch_feed(&api, &json!({}))?;

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{mime} {name}: want one record, got {records:?}");
        };
        assert_eq!(
            asked(&api, "download", TRANSCRIPT),
            text,
            "{mime} {name}: {:?}",
            api.calls.borrow()
        );
        let stored = if text {
            "the notes".to_owned()
        } else {
            format!("{name} ({mime})")
        };
        assert_eq!(record.text, stored, "{mime} {name}");
    }
    Ok(())
}

/// A text file longer than `max_export_bytes` is stored by name and type, as any other uploaded
/// file is, with one warning that names it and the cap: told by the size Drive names, before any
/// download, or, when Drive names none, by a download the cap cut short. Control: a file of
/// exactly the cap is stored as its text, with no warning.
#[test]
fn an_oversize_text_file_is_stored_by_name_with_one_warning() -> Result<()> {
    let cap = 20;
    let name = "Long sync 2026-10-25_original.txt";
    let whole = "x".repeat(cap);
    for (size, truncated, kept) in [
        (Some(cap + 1), false, false),
        (None, true, false),
        (Some(cap), false, true),
    ] {
        let api = feed_of(
            vec![uploaded(TRANSCRIPT, name, "text/plain", size)],
            &[(TRANSCRIPT, &whole, truncated)],
        );
        let messages = fetch_feed(&api, &json!({"max_export_bytes": cap}))?;
        let label = format!("size {size:?}, truncated {truncated}");

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{label}: want one record, got {records:?}");
        };
        let warnings = warnings(&messages);
        assert_eq!(
            asked(&api, "download", TRANSCRIPT),
            size.is_none_or(|size| size <= cap),
            "{label}: {:?}",
            api.calls.borrow()
        );
        if kept {
            assert_eq!(record.text, whole, "{label}");
            assert_eq!(warnings, Vec::<String>::new(), "{label}");
            continue;
        }
        assert_eq!(record.text, format!("{name} (text/plain)"), "{label}");
        let [warning] = warnings.as_slice() else {
            bail!("{label}: want one warning, got {warnings:?}");
        };
        for named in [
            format!("drive:{TRANSCRIPT} {name}"),
            format!("{cap} bytes"),
            "max_export_bytes".to_owned(),
            "stored as metadata only".to_owned(),
        ] {
            assert!(warning.contains(&named), "{label}: {named}: {warning}");
        }
        if let Some(size) = size {
            assert!(warning.contains(&size.to_string()), "{label}: {warning}");
        }
    }
    Ok(())
}

/// A file that is neither a Google document nor text, such as a meeting's audio, is still stored
/// by name and type with a warning, and Drive is asked for none of its content.
#[test]
fn a_binary_file_is_still_stored_by_name() -> Result<()> {
    let audio = "1WeeklySyncAudioExample00000";
    let name = "audio-20261025170000.mp3";
    let api = feed_of(
        vec![uploaded(audio, name, "audio/mpeg", Some(15_784_208))],
        &[],
    );
    let messages = fetch_feed(&api, &json!({}))?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, format!("{name} (audio/mpeg)"));
    assert!(
        !asked(&api, "download", audio) && !asked(&api, "export", audio),
        "{:?}",
        api.calls.borrow()
    );
    let warnings = warnings(&messages);
    let [warning] = warnings.as_slice() else {
        bail!("want one warning, got {warnings:?}");
    };
    assert!(
        warning.contains(&format!("drive:{audio} {name} is audio/mpeg")),
        "{warning}"
    );
    assert!(warning.contains("stored as metadata only"), "{warning}");
    Ok(())
}

/// A Google document is still exported, and never downloaded, beside a text file in the same
/// feed, which is downloaded, and never exported.
#[test]
fn a_google_document_is_still_exported_beside_a_text_file() -> Result<()> {
    let plan = "1QuarterlyPlanExample0000000";
    let mut api = feed_of(
        vec![
            document(plan, "Quarterly plan"),
            uploaded(
                TRANSCRIPT,
                "Weekly sync 2026-10-25_original.txt",
                "text/plain",
                Some(TRANSCRIPT_TEXT.len()),
            ),
        ],
        &[(TRANSCRIPT, TRANSCRIPT_TEXT, false)],
    );
    api.exports = BTreeMap::from([(
        plan.to_owned(),
        ("The plan is to ship in March.".to_owned(), false),
    )]);
    let messages = fetch_feed(&api, &json!({}))?;

    let calls = api.calls.borrow().clone();
    assert!(
        calls.contains(&format!("export {plan} text/plain")),
        "{calls:?}"
    );
    assert!(!asked(&api, "download", plan), "{calls:?}");
    assert!(asked(&api, "download", TRANSCRIPT), "{calls:?}");
    assert!(!asked(&api, "export", TRANSCRIPT), "{calls:?}");
    assert_eq!(*api.export_limits.borrow(), [5 * 1024 * 1024]);
    let stored: Vec<(String, String)> = records(&messages)
        .into_iter()
        .map(|record| (record.pointer, record.text))
        .collect();
    assert_eq!(
        stored,
        [
            (
                format!("drive:{plan}"),
                "The plan is to ship in March.".to_owned()
            ),
            (format!("drive:{TRANSCRIPT}"), TRANSCRIPT_TEXT.to_owned()),
        ]
    );
    assert_eq!(warnings(&messages), Vec::<String>::new());
    Ok(())
}

/// A text file Drive will not let the caller download, for a reason that is the file itself, is
/// stored by name with a warning that names Drive's status, and the cursor moves past it.
#[test]
fn a_text_file_drive_will_not_download_is_stored_by_name_and_moves_the_cursor() -> Result<()> {
    let name = "Weekly sync 2026-10-25_original.txt";
    let mut api = feed_of(
        vec![uploaded(TRANSCRIPT, name, "text/plain", Some(64))],
        &[],
    );
    api.refused = BTreeMap::from([(TRANSCRIPT.to_owned(), 403)]);
    let messages = fetch_feed(&api, &json!({}))?;

    assert!(
        asked(&api, "download", TRANSCRIPT),
        "{:?}",
        api.calls.borrow()
    );
    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, format!("{name} (text/plain)"));
    let warnings = warnings(&messages);
    let [warning] = warnings.as_slice() else {
        bail!("want one warning, got {warnings:?}");
    };
    assert!(
        warning.contains(&format!(
            "drive:{TRANSCRIPT} {name} could not be downloaded (Drive answered 403)"
        )),
        "{warning}"
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_CHANGES),
        Some("token-2@2026-10-25T18:00:00Z".to_owned())
    );
    Ok(())
}

/// A download refused for the caller, not the file, such as a spent daily limit, ends the stream
/// with an error that names the file, and its cursor stays where it was, so a later run reads
/// the text.
#[test]
fn a_download_refused_for_the_caller_stops_the_stream() -> Result<()> {
    let name = "Weekly sync 2026-10-25_original.txt";
    let mut api = feed_of(
        vec![uploaded(TRANSCRIPT, name, "text/plain", Some(64))],
        &[],
    );
    api.failed = BTreeMap::from([(
        TRANSCRIPT.to_owned(),
        format!("Google drive/v3/files/{TRANSCRIPT} returned 403: Daily Limit Exceeded"),
    )]);
    let messages = fetch_feed(&api, &json!({}))?;

    assert!(records(&messages).is_empty());
    let error = messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream,
            status: StreamStatus::Error,
            cursor: None,
            error,
            ..
        } if stream == STREAM_CHANGES => error.clone(),
        _ => None,
    });
    assert!(
        error.as_deref().is_some_and(
            |error| error.contains(&format!("drive:{TRANSCRIPT} {name}"))
                && error.contains("Daily Limit Exceeded")
        ),
        "{error:?}"
    );
    Ok(())
}
