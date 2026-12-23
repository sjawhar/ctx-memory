//! Drive records: the text Drive reads or downloads of a file, its cap, refusals, and the
//! record's fields.

use super::fixtures::*;

const PLAN: &str = "1QuarterlyPlanExample0000000";
/// A transcript a meeting recorder uploads as a plain-text file, and its text.
const TRANSCRIPT: &str = "1WeeklySyncOriginalTextExampl";
const TRANSCRIPT_TEXT: &str = "Ada: we ship in March.\nGrace: agreed, March it is.";

/// A listing of `files`, each text in `texts` and each content in `contents`.
fn listing_of(
    files: Vec<Value>,
    texts: &[(&str, &str)],
    contents: &[(&str, &[u8])],
) -> FakeDriveApi {
    FakeDriveApi {
        listings: vec![("modifiedTime >".to_owned(), files)],
        texts: super::fixtures::texts(texts),
        contents: contents
            .iter()
            .map(|(id, bytes)| ((*id).to_owned(), bytes.to_vec()))
            .collect(),
        ..FakeDriveApi::default()
    }
}

/// A first fetch of the `drive` stream alone, with `settings` beside `"meet": false`.
fn fetch(api: &FakeDriveApi, settings: &Value) -> Result<Vec<Message>> {
    let config = with(json!({"meet": false}), settings.clone());
    run_fetch(api, &request(config, None)?)
}

/// The cursor a first fetch names once it read the one file it listed, modified at 17:00.
fn moved_past(id: &str) -> String {
    format!("2026-10-25T18:00:00Z;{id}@2026-10-25T17:00:00Z")
}

/// A Google document is stored as the text `read_file_content` makes of it, and the source
/// declares that text verbatim.
#[test]
fn a_google_document_is_stored_as_the_text_drive_reads() -> Result<()> {
    let api = listing_of(
        vec![document(PLAN, "Quarterly plan")],
        &[(PLAN, "The plan is to ship in March.")],
        &[],
    );
    let messages = fetch(&api, &json!({}))?;

    let verbatim = messages.iter().find_map(|message| match message {
        Message::Hello { verbatim, .. } => Some(*verbatim),
        _ => None,
    });
    assert_eq!(verbatim, Some(true));
    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, "The plan is to ship in March.");
    assert_eq!(
        *api.calls.borrow().get(1).context("a read")?,
        format!("read {PLAN}")
    );
    assert_eq!(warnings(&messages), Vec::<String>::new());
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(moved_past(PLAN))
    );
    Ok(())
}

/// A Sheets, Slides or PDF file is read the same way, and never downloaded.
#[test]
fn sheets_slides_and_pdf_files_are_read_as_text() -> Result<()> {
    for mime in [
        "application/vnd.google-apps.spreadsheet",
        "application/vnd.google-apps.presentation",
        "application/pdf",
    ] {
        let api = listing_of(
            vec![file_of(
                PLAN,
                "Quarterly plan",
                mime,
                "2026-10-25T17:00:00Z",
            )],
            &[(PLAN, "Q1, Q2\nship, review")],
            &[],
        );
        let messages = fetch(&api, &json!({}))?;

        assert_eq!(
            records(&messages)
                .first()
                .map(|record| record.text.as_str()),
            Some("Q1, Q2\nship, review"),
            "{mime}"
        );
        assert!(api.asked("read", PLAN), "{mime}: {:?}", api.calls.borrow());
        assert!(!api.asked("download", PLAN), "{mime}");
        assert_eq!(warnings(&messages), Vec::<String>::new(), "{mime}");
    }
    Ok(())
}

/// A text longer than `max_export_bytes` is stored up to the cap, cut at a character's boundary,
/// with one warning that names the file and the cap. Control: a text of exactly the cap is
/// stored whole, with no warning.
#[test]
fn a_text_longer_than_max_export_bytes_is_cut_there_with_a_warning() -> Result<()> {
    // Twenty-one bytes: the cap of twenty falls inside the two bytes of the last `é`.
    for (text, kept, warned) in [
        ("x".repeat(19) + "é", "x".repeat(19), true),
        ("x".repeat(20), "x".repeat(20), false),
    ] {
        let api = listing_of(vec![document(PLAN, "Big sheet")], &[(PLAN, &text)], &[]);
        let messages = fetch(&api, &json!({"max_export_bytes": 20}))?;

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{text}: want one record, got {records:?}");
        };
        assert_eq!(record.text, kept);
        let warnings = warnings(&messages);
        if warned {
            let [warning] = warnings.as_slice() else {
                bail!("want one warning, got {warnings:?}");
            };
            assert!(
                warning.contains(&format!("drive:{PLAN} Big sheet"))
                    && warning.contains("20 bytes"),
                "{warning}"
            );
        } else {
            assert_eq!(warnings, Vec::<String>::new());
        }
        assert_eq!(
            stream_cursor(&messages, STREAM_DRIVE),
            Some(moved_past(PLAN))
        );
    }
    Ok(())
}

/// A file Drive makes no text of (`textFormattingNotSupported`), such as a scanned PDF, is stored
/// by title and type with a warning that names it.
#[test]
fn a_file_drive_makes_no_text_of_is_stored_as_metadata() -> Result<()> {
    let mut api = listing_of(
        vec![file_of(
            PLAN,
            "Scanned contract.pdf",
            "application/pdf",
            "2026-10-25T17:00:00Z",
        )],
        &[],
        &[],
    );
    api.unformatted = BTreeSet::from([PLAN.to_owned()]);
    let messages = fetch(&api, &json!({}))?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, "Scanned contract.pdf (application/pdf)");
    let warnings = warnings(&messages);
    let [warning] = warnings.as_slice() else {
        bail!("want one warning, got {warnings:?}");
    };
    assert!(
        warning.contains(&format!("drive:{PLAN} Scanned contract.pdf"))
            && warning.contains("textFormattingNotSupported")
            && warning.contains("stored as metadata only"),
        "{warning}"
    );
    Ok(())
}

/// A document Drive refuses to read for a reason that is the file itself is stored by title and
/// type with a warning that names Drive's code; Drive's own words go to the warning's detail,
/// the job log's, alone. The cursor moves past it, and the document beside it is read.
#[test]
fn a_document_drive_refuses_is_stored_as_metadata_and_moves_the_cursor() -> Result<()> {
    let restricted = "1RestrictedPlanExample000000";
    let mut api = listing_of(
        vec![
            document(restricted, "Restricted plan"),
            document(PLAN, "Quarterly plan"),
        ],
        &[(PLAN, "The plan is to ship in March.")],
        &[],
    );
    api.refused = BTreeMap::from([(restricted.to_owned(), 403)]);
    let messages = fetch(&api, &json!({}))?;

    let records = records(&messages);
    let stored = records
        .iter()
        .find(|record| record.pointer == format!("drive:{restricted}"))
        .context("the refused document is still recorded")?;
    assert_eq!(
        stored.text,
        "Restricted plan (application/vnd.google-apps.document)"
    );
    assert!(records
        .iter()
        .any(|record| record.text == "The plan is to ship in March."));
    let (message, detail) = messages
        .iter()
        .find_map(|message| match message {
            Message::Warning {
                message, detail, ..
            } => Some((message.clone(), detail.clone())),
            _ => None,
        })
        .context("the refusal warns")?;
    assert_eq!(
        message,
        format!("drive:{restricted} Restricted plan could not be read (Drive answered 403); stored as metadata only")
    );
    assert!(!message.contains("refused by the fake"), "{message}");
    assert!(
        detail
            .as_deref()
            .is_some_and(|detail| detail.contains("refused by the fake")),
        "{detail:?}"
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!(
            "2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00Z,{restricted}@2026-10-25T17:00:00Z"
        ))
    );
    Ok(())
}

/// A read that fails for a reason that is not the file itself ends the stream with an error that
/// names the file and the cause, stores nothing, and proposes no cursor.
#[test]
fn a_read_that_fails_for_another_reason_stops_the_stream() -> Result<()> {
    let mut api = listing_of(vec![document(PLAN, "Quarterly plan")], &[], &[]);
    api.failed = BTreeMap::from([(
        PLAN.to_owned(),
        "Google's read_file_content answered an error: Request had insufficient authentication scopes.".to_owned(),
    )]);
    let messages = fetch(&api, &json!({}))?;

    assert!(records(&messages).is_empty());
    let error = stream_error(&messages, STREAM_DRIVE).context("the stream failed")?;
    assert!(
        error.contains(&format!("reading drive:{PLAN} Quarterly plan"))
            && error.contains("insufficient authentication scopes"),
        "{error}"
    );
    Ok(())
}

/// A file that is neither a Google document, a PDF nor text, such as a meeting's audio, is
/// stored by title and type with a warning, and Drive is asked for none of its content.
#[test]
fn any_other_file_is_stored_by_title_with_a_warning() -> Result<()> {
    let audio = "1WeeklySyncAudioExample00000";
    let title = "audio-20261025170000.mp3";
    let api = listing_of(
        vec![uploaded(audio, title, "audio/mpeg", Some(15_784_208))],
        &[],
        &[],
    );
    let messages = fetch(&api, &json!({}))?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, format!("{title} (audio/mpeg)"));
    assert!(
        !api.asked("download", audio) && !api.asked("read", audio),
        "{:?}",
        api.calls.borrow()
    );
    let warnings = warnings(&messages);
    let [warning] = warnings.as_slice() else {
        bail!("want one warning, got {warnings:?}");
    };
    assert!(
        warning.contains(&format!("drive:{audio} {title} is audio/mpeg"))
            && warning.contains("stored as metadata only"),
        "{warning}"
    );
    Ok(())
}

/// A plain-text file, such as the transcript a meeting recorder uploads, is stored as the text of
/// the bytes `download_file_content` gives, with no warning, and never read as a document.
#[test]
fn a_text_file_is_stored_as_its_downloaded_text() -> Result<()> {
    let title = "Weekly sync 2026-10-25_original.txt";
    let api = listing_of(
        vec![uploaded(
            TRANSCRIPT,
            title,
            "text/plain",
            Some(TRANSCRIPT_TEXT.len()),
        )],
        &[],
        &[(TRANSCRIPT, TRANSCRIPT_TEXT.as_bytes())],
    );
    let messages = fetch(&api, &json!({}))?;

    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.pointer, format!("drive:{TRANSCRIPT}"));
    assert_eq!(record.title.as_deref(), Some(title));
    assert_eq!(record.text, TRANSCRIPT_TEXT);
    assert!(api.asked("download", TRANSCRIPT));
    assert!(!api.asked("read", TRANSCRIPT), "{:?}", api.calls.borrow());
    assert_eq!(warnings(&messages), Vec::<String>::new());
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(moved_past(TRANSCRIPT))
    );
    Ok(())
}

/// Text is told by the type Drive names, `text/plain`, `text/markdown` or `text/x-markdown`, or,
/// when Drive names only the generic `application/octet-stream`, by a `.txt` or `.md` title in
/// any case. Control: a generic file of another title, and a file of another type whatever its
/// title, are stored by title and type, and never downloaded.
#[test]
fn a_text_file_is_told_by_its_type_or_by_a_generic_files_title() -> Result<()> {
    for (mime, title, text) in [
        ("text/plain", "notes.txt", true),
        ("text/markdown", "summary.md", true),
        ("text/x-markdown", "summary.md", true),
        ("application/octet-stream", "summary.md", true),
        ("application/octet-stream", "NOTES.TXT", true),
        ("application/octet-stream", "recording.bin", false),
        ("application/octet-stream", "notes.txt.zip", false),
        ("application/zip", "notes.txt", false),
    ] {
        let api = listing_of(
            vec![uploaded(TRANSCRIPT, title, mime, None)],
            &[],
            &[(TRANSCRIPT, b"the notes")],
        );
        let messages = fetch(&api, &json!({}))?;

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{mime} {title}: want one record, got {records:?}");
        };
        assert_eq!(
            api.asked("download", TRANSCRIPT),
            text,
            "{mime} {title}: {:?}",
            api.calls.borrow()
        );
        let stored = if text {
            "the notes".to_owned()
        } else {
            format!("{title} ({mime})")
        };
        assert_eq!(record.text, stored, "{mime} {title}");
    }
    Ok(())
}

/// A text file longer than `max_export_bytes` is stored by title and type, as any other uploaded
/// file is, with one warning that names it and the cap: told by the size Drive names, before any
/// download, and the warning then names that size; by its bytes, when Drive names no size or too
/// small a one, and the warning names no size; or by its text, decoded, being longer than the cap
/// though its bytes are not. Control: a file of exactly the cap is stored as its text.
#[test]
fn an_oversize_text_file_is_stored_by_title_with_one_warning() -> Result<()> {
    let cap = 20;
    let title = "Long sync 2026-10-25_original.txt";
    let whole = "x".repeat(cap);
    let longer = "x".repeat(cap + 1);
    // UTF-16 with its byte-order mark: two bytes a character, where UTF-8 takes three, so twenty
    // bytes decode to twenty-seven.
    let grown: Vec<u8> = [0xFF_u8, 0xFE]
        .into_iter()
        .chain("中".repeat(9).encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    for (size, answer, named) in [
        (Some(cap + 1), longer.as_bytes(), Some(cap + 1)),
        (None, longer.as_bytes(), None),
        (Some(10), longer.as_bytes(), None),
        (Some(cap), grown.as_slice(), None),
        (Some(cap), whole.as_bytes(), None),
    ] {
        let api = listing_of(
            vec![uploaded(TRANSCRIPT, title, "text/plain", size)],
            &[],
            &[(TRANSCRIPT, answer)],
        );
        let messages = fetch(&api, &json!({"max_export_bytes": cap}))?;
        let label = format!("size {size:?}, {} bytes", answer.len());

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{label}: want one record, got {records:?}");
        };
        let warnings = warnings(&messages);
        assert_eq!(
            api.asked("download", TRANSCRIPT),
            size.is_none_or(|size| size <= cap),
            "{label}: {:?}",
            api.calls.borrow()
        );
        if answer == whole.as_bytes() {
            assert_eq!(record.text, whole, "{label}");
            assert_eq!(warnings, Vec::<String>::new(), "{label}");
            continue;
        }
        assert_eq!(record.text, format!("{title} (text/plain)"), "{label}");
        let [warning] = warnings.as_slice() else {
            bail!("{label}: want one warning, got {warnings:?}");
        };
        for wanted in [
            format!("drive:{TRANSCRIPT} {title}"),
            format!("{cap} bytes"),
            "max_export_bytes".to_owned(),
            "stored as metadata only".to_owned(),
        ] {
            assert!(warning.contains(&wanted), "{label}: {wanted}: {warning}");
        }
        match (named, size) {
            (Some(named), _) => assert!(
                warning.contains(&format!("of {named} bytes")),
                "{label}: {warning}"
            ),
            (None, Some(size)) => assert!(
                !warning.contains(&format!("of {size} bytes")),
                "{label}: {warning}"
            ),
            (None, None) => {}
        }
    }
    Ok(())
}

/// A text file that begins with a UTF-16 byte-order mark is read as UTF-16 and the mark is
/// dropped; one that begins with UTF-8's mark is read as UTF-8 without it.
#[test]
fn a_text_file_is_read_by_its_byte_order_mark() -> Result<()> {
    let utf16: Vec<u8> = [0xFF_u8, 0xFE]
        .into_iter()
        .chain(TRANSCRIPT_TEXT.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    let utf16_be: Vec<u8> = [0xFE_u8, 0xFF]
        .into_iter()
        .chain(TRANSCRIPT_TEXT.encode_utf16().flat_map(u16::to_be_bytes))
        .collect();
    let utf8: Vec<u8> = [0xEF_u8, 0xBB, 0xBF]
        .into_iter()
        .chain(TRANSCRIPT_TEXT.bytes())
        .collect();
    for bytes in [utf16, utf16_be, utf8] {
        let api = listing_of(
            vec![uploaded(TRANSCRIPT, "transcript.txt", "text/plain", None)],
            &[],
            &[(TRANSCRIPT, &bytes)],
        );
        let messages = fetch(&api, &json!({}))?;
        assert_eq!(
            records(&messages)
                .first()
                .map(|record| record.text.as_str()),
            Some(TRANSCRIPT_TEXT),
            "{bytes:?}"
        );
    }
    Ok(())
}

/// A text file whose content is not text, more than 1% of it NUL or not valid in its encoding
/// (U+FFFD), as a binary file named `.txt` or UTF-16 with no byte-order mark is, is stored by
/// title and type with one warning that names it, and none of its content is stored. Control: a
/// text with one such character in 200 is stored as its text.
#[test]
fn a_text_file_whose_content_is_not_text_is_stored_by_title() -> Result<()> {
    let title = "capture.txt";
    let utf16_le: Vec<u8> = "the follow-up is tracked"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let noise: Vec<u8> = [0xFF_u8, 0xFE, b'P', b'K', 3, 4, 0xC0]
        .repeat(20)
        .into_iter()
        .skip(2)
        .collect();
    let mostly_text = format!("{}\0", "x".repeat(199)).into_bytes();
    for (answer, kept) in [(&utf16_le, false), (&noise, false), (&mostly_text, true)] {
        let api = listing_of(
            vec![uploaded(
                TRANSCRIPT,
                title,
                "text/plain",
                Some(answer.len()),
            )],
            &[],
            &[(TRANSCRIPT, answer)],
        );
        let messages = fetch(&api, &json!({}))?;

        let records = records(&messages);
        let [record] = records.as_slice() else {
            bail!("{answer:?}: want one record, got {records:?}");
        };
        let warnings = warnings(&messages);
        if kept {
            assert_eq!(record.text.as_bytes(), answer.as_slice());
            assert_eq!(warnings, Vec::<String>::new());
            continue;
        }
        assert_eq!(record.text, format!("{title} (text/plain)"), "{answer:?}");
        let [warning] = warnings.as_slice() else {
            bail!("{answer:?}: want one warning, got {warnings:?}");
        };
        assert!(
            warning.contains(&format!("drive:{TRANSCRIPT} {title}"))
                && warning.contains("not text")
                && warning.contains("stored as metadata only"),
            "{warning}"
        );
    }
    Ok(())
}

/// A Google document is read, and never downloaded, beside a text file in the same listing,
/// which is downloaded, and never read.
#[test]
fn a_google_document_is_read_beside_a_downloaded_text_file() -> Result<()> {
    let api = listing_of(
        vec![
            document(PLAN, "Quarterly plan"),
            uploaded(
                TRANSCRIPT,
                "Weekly sync 2026-10-25_original.txt",
                "text/plain",
                Some(TRANSCRIPT_TEXT.len()),
            ),
        ],
        &[(PLAN, "The plan is to ship in March.")],
        &[(TRANSCRIPT, TRANSCRIPT_TEXT.as_bytes())],
    );
    let messages = fetch(&api, &json!({}))?;

    assert!(api.asked("read", PLAN) && !api.asked("download", PLAN));
    assert!(api.asked("download", TRANSCRIPT) && !api.asked("read", TRANSCRIPT));
    let stored: Vec<(String, String)> = records(&messages)
        .into_iter()
        .map(|record| (record.pointer, record.text))
        .collect();
    assert_eq!(
        stored,
        [
            (
                format!("drive:{PLAN}"),
                "The plan is to ship in March.".to_owned()
            ),
            (format!("drive:{TRANSCRIPT}"), TRANSCRIPT_TEXT.to_owned()),
        ]
    );
    assert_eq!(warnings(&messages), Vec::<String>::new());
    Ok(())
}

/// A text file Drive will not let the caller download, for a reason that is the file itself, is
/// stored by title with a warning that names Drive's code, and the cursor moves past it.
#[test]
fn a_text_file_drive_will_not_download_is_stored_by_title_and_moves_the_cursor() -> Result<()> {
    let title = "Weekly sync - Chat.txt";
    let mut api = listing_of(
        vec![uploaded(TRANSCRIPT, title, "text/plain", Some(64))],
        &[],
        &[],
    );
    api.refused = BTreeMap::from([(TRANSCRIPT.to_owned(), 403)]);
    let messages = fetch(&api, &json!({}))?;

    assert!(api.asked("download", TRANSCRIPT));
    let records = records(&messages);
    let [record] = records.as_slice() else {
        bail!("want one record, got {records:?}");
    };
    assert_eq!(record.text, format!("{title} (text/plain)"));
    let warnings = warnings(&messages);
    let [warning] = warnings.as_slice() else {
        bail!("want one warning, got {warnings:?}");
    };
    assert!(
        warning.contains(&format!(
            "drive:{TRANSCRIPT} {title} could not be downloaded (Drive answered 403)"
        )),
        "{warning}"
    );
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(moved_past(TRANSCRIPT))
    );
    Ok(())
}

/// A download refused for the caller, not the file, such as a spent daily limit, ends the stream
/// with an error that names the file, and its cursor stays where it was, so a later run reads
/// the text.
#[test]
fn a_download_that_fails_for_another_reason_stops_the_stream() -> Result<()> {
    let title = "Weekly sync 2026-10-25_original.txt";
    let mut api = listing_of(
        vec![uploaded(TRANSCRIPT, title, "text/plain", Some(64))],
        &[],
        &[],
    );
    api.failed = BTreeMap::from([(
        TRANSCRIPT.to_owned(),
        "Google's daily limit of Drive MCP requests for this credential was reached".to_owned(),
    )]);
    let messages = fetch(&api, &json!({}))?;

    assert!(records(&messages).is_empty());
    let error = stream_error(&messages, STREAM_DRIVE).context("the stream failed")?;
    assert!(
        error.contains(&format!("downloading drive:{TRANSCRIPT} {title}"))
            && error.contains("daily limit"),
        "{error}"
    );
    Ok(())
}

/// A record takes its fields from the file `search_files` gives: its title, its link
/// (`viewUrl`), its modified time, and as its author whoever last modified it, by name, else by
/// address, else its owner by name, else by address; its raw data is the file as Google gave it.
#[test]
fn a_record_takes_its_fields_from_the_file_drive_lists() -> Result<()> {
    let listed = json!({
        "id": PLAN,
        "title": "Quarterly plan",
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": "2026-10-25T17:00:00.123Z",
        "viewUrl": format!("https://docs.google.com/document/d/{PLAN}/edit"),
        "owner": "grace@example.org",
        "ownerName": "Grace Hopper",
        "lastModifyingUserName": "Ada Lovelace",
        "lastModifyingUserEmail": "ada@example.org",
        "fileSize": "1024",
        "parentId": "1PlansFolderExample000000000",
        "sharedDriveId": "0AEXAMPLEDRIVE",
        "description": "The plan for the quarter."
    });
    let api = listing_of(
        vec![listed.clone()],
        &[(PLAN, "The plan is to ship in March.")],
        &[],
    );
    let messages = fetch(&api, &json!({}))?;

    let stored = records(&messages);
    let [record] = stored.as_slice() else {
        bail!("want one record, got {stored:?}");
    };
    assert_eq!(record.pointer, format!("drive:{PLAN}"));
    assert_eq!(record.stream, STREAM_DRIVE);
    assert_eq!(record.ts, at("2026-10-25T17:00:00.123Z")?);
    assert_eq!(record.label.as_deref(), Some("drive"));
    assert_eq!(record.title.as_deref(), Some("Quarterly plan"));
    assert_eq!(
        record.url.as_deref(),
        Some(format!("https://docs.google.com/document/d/{PLAN}/edit").as_str())
    );
    assert_eq!(record.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(record.aliases, [PLAN]);
    assert!(!record.context);
    assert_eq!(record.raw, listed);
    assert_eq!(
        stream_cursor(&messages, STREAM_DRIVE),
        Some(format!(
            "2026-10-25T18:00:00Z;{PLAN}@2026-10-25T17:00:00.123Z"
        ))
    );

    let field = |name: &str| listed.get(name).cloned().unwrap_or_default();
    for (kept, author) in [
        (
            json!({"lastModifyingUserEmail": field("lastModifyingUserEmail"), "owner": field("owner"), "ownerName": field("ownerName")}),
            "ada@example.org",
        ),
        (
            json!({"owner": field("owner"), "ownerName": field("ownerName")}),
            "Grace Hopper",
        ),
        (json!({"owner": field("owner")}), "grace@example.org"),
    ] {
        let file = with(
            json!({
                "id": PLAN,
                "title": "Quarterly plan",
                "mimeType": "application/vnd.google-apps.document",
                "modifiedTime": "2026-10-25T17:00:00Z"
            }),
            kept,
        );
        let api = listing_of(vec![file], &[(PLAN, "plan")], &[]);
        let messages = fetch(&api, &json!({}))?;
        assert_eq!(
            records(&messages)
                .first()
                .and_then(|record| record.author.clone())
                .as_deref(),
            Some(author)
        );
    }
    Ok(())
}
