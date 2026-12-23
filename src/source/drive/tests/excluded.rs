//! Files the deployment never stores because they name a key, a term, a repository or an address
//! of the content net.

use super::fixtures::*;

/// A document whose title names an excluded issue, one whose text links into the excluded
/// project, and one that names neither.
const NAMED: &str = "1SynthRolloutPlanExample0000";
const INSIDE: &str = "1WeeklyNotesExample000000000";
const KEPT: &str = "1QuarterlyPlanExample0000000";
const DRIVE: &str = "0AEXAMPLEDRIVE";

fn files() -> Vec<Value> {
    vec![
        document(NAMED, "SYNTH-12 rollout plan"),
        document(INSIDE, "Weekly notes"),
        document(KEPT, "Quarterly plan"),
    ]
}

/// The texts of `files()`: the one inside the project's is longer than the cap of 30 bytes the
/// tests set, so reading it raises a warning that names the file.
fn read() -> BTreeMap<String, String> {
    texts(&[
        (NAMED, "the rollout"),
        (INSIDE, "see dispatch://SYNTH/artifact/plan, and more"),
        (KEPT, "ship in March"),
    ])
}

/// A Drive that lists `files()` on the stream `path` names, with that stream's configuration
/// and the stream itself: everything the credential sees, a shared drive, or the Meet folder.
fn drive_for(path: &str) -> (FakeDriveApi, Value, String) {
    match path {
        "drive" => (
            FakeDriveApi {
                listings: vec![("modifiedTime >".to_owned(), files())],
                texts: read(),
                ..FakeDriveApi::default()
            },
            json!({"meet": false}),
            STREAM_DRIVE.to_owned(),
        ),
        "shared drive" => (
            FakeDriveApi {
                listings: vec![(format!("'{DRIVE}' in ancestors"), files())],
                texts: read(),
                ..FakeDriveApi::default()
            },
            json!({"changes": false, "meet": false, "shared_drives": [DRIVE]}),
            format!("shared-drive:{DRIVE}"),
        ),
        _ => (
            FakeDriveApi {
                listings: meet_listings(files()),
                texts: read(),
                ..FakeDriveApi::default()
            },
            json!({"changes": false}),
            STREAM_MEET.to_owned(),
        ),
    }
}

/// A file that names an excluded key is stored on no stream. One whose title names the key is
/// not even read, and one whose text does leaves no warning naming it in the window. Each
/// stream's cursor moves as before. Control: with no key configured, every stream stores all
/// three files and warns of the long text.
#[test]
fn a_file_that_names_an_excluded_key_is_stored_on_no_stream() -> Result<()> {
    for path in ["drive", "shared drive", "meet"] {
        for excluded in [true, false] {
            let (api, mut config, stream) = drive_for(path);
            config = with(config, json!({"max_export_bytes": 30}));
            if excluded {
                config = with(config, json!({"exclude_keys": ["SYNTH"]}));
            }
            let messages = run_fetch(&api, &request(config, None)?)?;
            let stored = pointers(&messages);
            let named_inside = warnings(&messages)
                .iter()
                .any(|warning| warning.contains(INSIDE));
            if excluded {
                assert_eq!(stored, [format!("drive:{KEPT}")], "{path}");
                assert!(!named_inside, "{path}: {:?}", warnings(&messages));
                assert!(
                    !api.asked("read", NAMED),
                    "{path}: {:?}",
                    api.calls.borrow()
                );
            } else {
                let mut all = [NAMED, INSIDE, KEPT].map(|id| format!("drive:{id}"));
                all.sort();
                assert_eq!(stored, all, "{path}");
                assert!(named_inside, "{path}: {:?}", warnings(&messages));
                assert!(api.asked("read", NAMED), "{path}");
            }
            // Each file is seen, withheld or not, so the next listing reads none of them again.
            let cursor = stream_cursor(&messages, &stream)
                .with_context(|| format!("{path}: the stream proposes a cursor"))?;
            for id in [NAMED, INSIDE, KEPT] {
                assert!(cursor.contains(id), "{path}: {cursor}");
            }
        }
    }
    Ok(())
}

/// A Drive whose first fetch lists `files`, reading `texts` and refusing `refused`.
fn listing_of(
    files: Vec<Value>,
    texts: BTreeMap<String, String>,
    refused: BTreeMap<String, u16>,
) -> FakeDriveApi {
    FakeDriveApi {
        listings: vec![("modifiedTime >".to_owned(), files)],
        texts,
        refused,
        ..FakeDriveApi::default()
    }
}

/// The configuration of a first fetch of the `drive` stream, with `extra` fields.
fn listing_config(extra: Value) -> Value {
    with(json!({"meet": false}), extra)
}

/// A file whose description names an excluded key is not read and not stored. Control: under a
/// description that names none, the file is stored, its record keeping the description Drive
/// gave.
#[test]
fn a_file_whose_description_names_a_key_is_not_read_or_stored() -> Result<()> {
    for (description, withheld) in [("SYNTH-12 rollout plan", true), ("rollout plan", false)] {
        let file = with(
            document(KEPT, "Quarterly plan"),
            json!({ "description": description }),
        );
        let api = listing_of(vec![file], read(), BTreeMap::new());
        let config = listing_config(json!({"exclude_keys": ["SYNTH"]}));
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = records(&messages);
        if withheld {
            assert!(stored.is_empty(), "{description}: {stored:?}");
            assert!(!api.asked("read", KEPT), "{:?}", api.calls.borrow());
        } else {
            let [record] = stored.as_slice() else {
                bail!("{description}: want one record, got {stored:?}");
            };
            assert_eq!(record.raw.get("description"), Some(&json!(description)));
        }
    }
    Ok(())
}

/// A file whose title names a private repository, or whose text names the project's name, is
/// not stored, and the one named by its title is not even read. A public repository is kept.
/// Control: with no term configured, all three are stored.
#[test]
fn a_file_that_names_a_repository_or_the_projects_name_is_not_stored() -> Result<()> {
    let files = vec![
        document(NAMED, "example-org/synth design notes"),
        document(INSIDE, "Weekly notes"),
        document(KEPT, "example-org/public-repo design notes"),
    ];
    let read = texts(&[
        (NAMED, "notes"),
        (INSIDE, "the project falcon plan"),
        (KEPT, "notes"),
    ]);
    for excluded in [true, false] {
        let api = listing_of(files.clone(), read.clone(), BTreeMap::new());
        let config = listing_config(if excluded {
            json!({"exclude_repositories": ["example-org/synth"], "exclude_terms": ["Project Falcon"]})
        } else {
            json!({})
        });
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = pointers(&messages);
        if excluded {
            assert_eq!(stored, [format!("drive:{KEPT}")]);
            assert!(!api.asked("read", NAMED), "{:?}", api.calls.borrow());
        } else {
            assert_eq!(stored.len(), 3, "{stored:?}");
        }
    }
    Ok(())
}

/// A file an excluded address owns or last modified, or holds a permission on, is not read and
/// not stored, though it names no key; the drop is logged by pointer, never by title or address.
/// A listing gives no permissions, so Drive is asked for them, only while the net names an
/// address and the file's owner and last modifier name none. A file only public addresses hold
/// is kept, and its record stores no permission. Control: with no address configured, no
/// permission is asked for and all four files are stored.
#[test]
fn a_file_an_excluded_address_owns_modified_or_is_shared_with_is_not_stored() -> Result<()> {
    let owned = "1OwnedPlanExample00000000000";
    let files = vec![
        with(
            document(owned, "Quarterly plan"),
            json!({"owner": "Outside@Partner.example"}),
        ),
        with(
            document(NAMED, "Quarterly plan"),
            json!({"lastModifyingUserEmail": "outside@partner.example"}),
        ),
        document(INSIDE, "Quarterly plan"),
        with(
            document(KEPT, "Quarterly plan"),
            json!({"owner": "ada@example.org"}),
        ),
    ];
    let read =
        BTreeMap::from([owned, NAMED, INSIDE, KEPT].map(|id| (id.to_owned(), "plan".to_owned())));
    for excluded in [true, false] {
        let mut api = listing_of(files.clone(), read.clone(), BTreeMap::new());
        api.permission_lists = BTreeMap::from([
            (
                INSIDE.to_owned(),
                vec!["outside@partner.example".to_owned()],
            ),
            (KEPT.to_owned(), vec!["ada@example.org".to_owned()]),
        ]);
        let config = listing_config(if excluded {
            json!({"exclude_emails": ["outside@partner.example"]})
        } else {
            json!({})
        });
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request(config, None)?)?;
        let mut logged = crate::source::content_net::tests::take_logged();
        logged.sort();
        for record in records(&messages) {
            assert!(record.raw.get("permissions").is_none(), "{}", record.raw);
        }
        let stored = pointers(&messages);
        if excluded {
            assert_eq!(stored, [format!("drive:{KEPT}")]);
            for id in [owned, NAMED, INSIDE] {
                assert!(!api.asked("read", id), "{id}: {:?}", api.calls.borrow());
            }
            assert!(!api.asked("permissions", owned) && !api.asked("permissions", NAMED));
            assert!(api.asked("permissions", INSIDE) && api.asked("permissions", KEPT));
            let mut want = [owned, NAMED, INSIDE].map(|id| {
                format!(
                    r#"{{"event":"withheld","reason":"private-address","pointer":"drive:{id}"}}"#
                )
            });
            want.sort();
            assert_eq!(logged, want);
        } else {
            assert_eq!(stored.len(), 4, "{stored:?}");
            assert!(
                !api.calls
                    .borrow()
                    .iter()
                    .any(|call| call.starts_with("permissions")),
                "{:?}",
                api.calls.borrow()
            );
            assert!(logged.is_empty(), "{logged:?}");
        }
    }
    Ok(())
}

/// While addresses are set, the record of a file kept stores no address of the person who last
/// modified it, and that address is never its author, though the file names no modifier by
/// name. Control (R9): with no address configured, the record keeps the last modifier's address,
/// which is then the author.
#[test]
fn the_last_modifiers_address_is_kept_only_while_no_address_is_excluded() -> Result<()> {
    let file = json!({
        "id": KEPT,
        "title": "Quarterly plan",
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": "2026-10-25T17:00:00Z",
        "lastModifyingUserEmail": "ada@example.org"
    });
    for excluded in [true, false] {
        let mut api = listing_of(vec![file.clone()], read(), BTreeMap::new());
        api.permission_lists = BTreeMap::from([(KEPT.to_owned(), Vec::new())]);
        let config = listing_config(if excluded {
            json!({"exclude_emails": ["outside@partner.example"]})
        } else {
            json!({})
        });
        let messages = run_fetch(&api, &request(config, None)?)?;
        let records = records(&messages);
        let [kept] = records.as_slice() else {
            bail!("want the file kept, got {records:?}");
        };
        let raw = kept.raw.to_string();
        if excluded {
            assert!(!raw.contains("ada@example.org"), "{raw}");
            assert_eq!(kept.author, None);
        } else {
            assert_eq!(kept.raw, file);
            assert_eq!(kept.author.as_deref(), Some("ada@example.org"));
        }
    }
    Ok(())
}

/// A shared-drive file is checked by its own permissions and by its drive's members, which the
/// source asks Drive for, each drive once a stream. A file an excluded address holds a permission
/// on, or whose drive it is a member of, is not stored; nor is one whose permissions, or whose
/// drive's members, Drive refuses to list, as it answers a reader: that drop is logged as
/// `permissions-unread`, by pointer, and the drive's refusal is asked once for both of its files.
/// Control: with no address configured, no permissions are asked for and all six are stored.
#[test]
fn a_shared_drive_file_is_checked_by_its_own_and_its_drives_permissions() -> Result<()> {
    let in_drive = |id: &str, drive: Option<&str>| {
        let file = document(id, "Quarterly plan");
        match drive {
            Some(drive) => with(file, json!({ "sharedDriveId": drive })),
            None => file,
        }
    };
    let files = vec![
        in_drive("file-member", Some("drive-outside")),
        in_drive("file-shared", Some("drive-public")),
        in_drive("file-public", Some("drive-public")),
        in_drive("file-unlisted", None),
        in_drive("file-drive-unlisted", Some("drive-unlisted")),
        in_drive("file-drive-unlisted-2", Some("drive-unlisted")),
    ];
    let ids = [
        "file-member",
        "file-shared",
        "file-public",
        "file-unlisted",
        "file-drive-unlisted",
        "file-drive-unlisted-2",
    ];
    let read = BTreeMap::from(ids.map(|id| (id.to_owned(), "plan".to_owned())));
    let listed = |address: &str| vec![address.to_owned()];
    let permission_lists = BTreeMap::from([
        ("file-member".to_owned(), listed("ada@example.org")),
        (
            "drive-outside".to_owned(),
            listed("Outside@Partner.example"),
        ),
        ("file-shared".to_owned(), listed("outside@partner.example")),
        ("file-public".to_owned(), listed("ada@example.org")),
        ("drive-public".to_owned(), listed("ada@example.org")),
        ("file-drive-unlisted".to_owned(), listed("ada@example.org")),
        (
            "file-drive-unlisted-2".to_owned(),
            listed("ada@example.org"),
        ),
    ]);
    let permission_refusals =
        BTreeSet::from(["file-unlisted".to_owned(), "drive-unlisted".to_owned()]);
    for excluded in [true, false] {
        let mut api = listing_of(files.clone(), read.clone(), BTreeMap::new());
        api.permission_lists = permission_lists.clone();
        api.permission_refusals = permission_refusals.clone();
        let config = listing_config(if excluded {
            json!({"exclude_emails": ["outside@partner.example"]})
        } else {
            json!({})
        });
        crate::source::content_net::tests::take_logged();
        let messages = run_fetch(&api, &request(config, None)?)?;
        let mut logged = crate::source::content_net::tests::take_logged();
        logged.sort();
        let stored = pointers(&messages);
        let asked = |id: &str| {
            api.calls
                .borrow()
                .iter()
                .filter(|call| **call == format!("permissions {id}"))
                .count()
        };
        if excluded {
            assert_eq!(stored, ["drive:file-public".to_owned()]);
            let line = |reason: &str, id: &str| {
                format!(r#"{{"event":"withheld","reason":"{reason}","pointer":"drive:{id}"}}"#)
            };
            let mut want = vec![
                line("private-address", "file-member"),
                line("private-address", "file-shared"),
                line("permissions-unread", "file-unlisted"),
                line("permissions-unread", "file-drive-unlisted"),
                line("permissions-unread", "file-drive-unlisted-2"),
            ];
            want.sort();
            assert_eq!(logged, want);
            assert_eq!(asked("drive-public"), 1, "{:?}", api.calls.borrow());
            assert_eq!(asked("drive-unlisted"), 1, "{:?}", api.calls.borrow());
        } else {
            assert_eq!(stored.len(), 6, "{stored:?}");
            assert!(
                !api.calls
                    .borrow()
                    .iter()
                    .any(|call| call.starts_with("permissions")),
                "{:?}",
                api.calls.borrow()
            );
        }
    }
    Ok(())
}

/// A permissions listing that fails for a reason that is not the file or drive itself ends the
/// stream with that error, on the file's own permissions and on its drive's members alike, as a
/// failed read does: the stream proposes no cursor, so the next fetch reads the file again, and
/// nothing of the file is stored. Control: when Drive lists the permissions, the stream ends
/// with its cursor and the file is stored.
#[test]
fn a_failed_permissions_listing_ends_the_stream_before_the_file() -> Result<()> {
    for (file, failing) in [
        (document("file-a", "Quarterly plan"), "file-a"),
        (
            with(
                document("file-a", "Quarterly plan"),
                json!({"sharedDriveId": "drive-a"}),
            ),
            "drive-a",
        ),
    ] {
        for fails in [true, false] {
            let mut api = listing_of(
                vec![file.clone()],
                texts(&[("file-a", "plan")]),
                BTreeMap::new(),
            );
            api.permission_lists = BTreeMap::from([
                ("file-a".to_owned(), vec!["ada@example.org".to_owned()]),
                ("drive-a".to_owned(), vec!["ada@example.org".to_owned()]),
            ]);
            if fails {
                api.permission_lists.remove(failing);
                api.permission_failures = BTreeMap::from([(
                    failing.to_owned(),
                    "Google's Drive MCP server answered get_file_permissions with 503: Backend Error".to_owned(),
                )]);
            }
            let config = listing_config(json!({"exclude_emails": ["outside@partner.example"]}));
            let messages = run_fetch(&api, &request(config, None)?)?;
            let stored = records(&messages);
            let cursor = stream_cursor(&messages, STREAM_DRIVE);
            if fails {
                assert!(stored.is_empty(), "{failing}: {stored:?}");
                assert_eq!(cursor, None, "{failing}: the stream proposes no cursor");
            } else {
                assert_eq!(stored.len(), 1, "{failing}: {stored:?}");
                assert!(
                    cursor.is_some(),
                    "{failing}: the stream proposes its cursor"
                );
            }
        }
    }
    Ok(())
}

/// The net reads the whole text Drive gives, though the record keeps `max_export_bytes` of it: a
/// key past the cap withholds the file, and no warning names it. Control: under a net that names
/// another key, the file is stored with the first `max_export_bytes` of its text and the warning
/// that says so.
#[test]
fn a_text_past_the_cap_is_checked_whole_and_cut_for_the_record() -> Result<()> {
    let text = "an introduction that runs past twenty bytes, then SYNTH-12";
    for (keys, withheld) in [(json!(["SYNTH"]), true), (json!(["OTHER"]), false)] {
        let api = listing_of(
            vec![document(KEPT, "Quarterly plan")],
            texts(&[(KEPT, text)]),
            BTreeMap::new(),
        );
        let config = listing_config(json!({"exclude_keys": keys, "max_export_bytes": 20}));
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = records(&messages);
        let named = warnings(&messages)
            .iter()
            .any(|warning| warning.contains(KEPT));
        if withheld {
            assert!(stored.is_empty(), "{stored:?}");
            assert!(!named, "{:?}", warnings(&messages));
        } else {
            let [record] = stored.as_slice() else {
                bail!("want one record, got {stored:?}");
            };
            assert_eq!(record.text, text.get(..20).unwrap_or_default());
            assert!(named, "{:?}", warnings(&messages));
        }
    }
    Ok(())
}

/// A file that is neither a Google document, a PDF nor text is never read: whatever it holds, it
/// is stored as its metadata alone, its title and type, never its content. A key in that metadata
/// withholds it. Control: the same archive under a title that names no key is stored.
#[test]
fn a_file_drive_reads_no_text_of_is_stored_as_metadata_alone() -> Result<()> {
    for (title, withheld) in [("report.zip", false), ("SYNTH-12 report.zip", true)] {
        let archive = file_of(KEPT, title, "application/zip", "2026-10-25T17:00:00Z");
        let api = listing_of(vec![archive], BTreeMap::new(), BTreeMap::new());
        let config = listing_config(json!({"exclude_keys": ["SYNTH"]}));
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = records(&messages);
        assert!(
            !api.asked("read", KEPT) && !api.asked("download", KEPT),
            "{title}: {:?}",
            api.calls.borrow()
        );
        if withheld {
            assert!(stored.is_empty(), "{title}: {stored:?}");
        } else {
            let [record] = stored.as_slice() else {
                bail!("{title}: want one record, got {stored:?}");
            };
            assert_eq!(record.text, "report.zip (application/zip)");
        }
    }
    Ok(())
}

/// A document Drive refuses to read is stored as its metadata alone. A key in that metadata
/// withholds it before any read is asked for. Control: the same document under a title that
/// names no key is asked for, refused and stored as metadata.
#[test]
fn a_refused_read_is_stored_as_metadata_alone() -> Result<()> {
    for (title, withheld) in [("Quarterly plan", false), ("SYNTH-12 plan", true)] {
        let api = listing_of(
            vec![document(KEPT, title)],
            BTreeMap::new(),
            BTreeMap::from([(KEPT.to_owned(), 403)]),
        );
        let config = listing_config(json!({"exclude_keys": ["SYNTH"]}));
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = records(&messages);
        if withheld {
            assert!(stored.is_empty(), "{title}: {stored:?}");
            assert!(!api.asked("read", KEPT), "{:?}", api.calls.borrow());
        } else {
            let [record] = stored.as_slice() else {
                bail!("{title}: want one record, got {stored:?}");
            };
            assert!(api.asked("read", KEPT));
            assert_eq!(
                record.text,
                "Quarterly plan (application/vnd.google-apps.document)"
            );
        }
    }
    Ok(())
}

/// A text file's downloaded text is checked by the net, as a document's text is: a key in it
/// withholds the file, and no warning names it. Control: under a net that names another key,
/// the file is stored as its text.
#[test]
fn a_text_files_download_is_checked_by_the_net() -> Result<()> {
    let text = "the follow-up is tracked in SYNTH-12";
    for (keys, withheld) in [(json!(["SYNTH"]), true), (json!(["OTHER"]), false)] {
        let mut api = listing_of(
            vec![uploaded(
                KEPT,
                "Weekly sync 2026-10-25_original.txt",
                "text/plain",
                Some(text.len()),
            )],
            BTreeMap::new(),
            BTreeMap::new(),
        );
        api.contents = BTreeMap::from([(KEPT.to_owned(), text.as_bytes().to_vec())]);
        let config = listing_config(json!({"exclude_keys": keys}));
        let messages = run_fetch(&api, &request(config, None)?)?;
        let stored = records(&messages);
        assert!(
            api.asked("download", KEPT),
            "{keys}: {:?}",
            api.calls.borrow()
        );
        if withheld {
            assert!(stored.is_empty(), "{stored:?}");
            assert!(
                !warnings(&messages)
                    .iter()
                    .any(|warning| warning.contains(KEPT)),
                "{:?}",
                warnings(&messages)
            );
        } else {
            let [record] = stored.as_slice() else {
                bail!("want one record, got {stored:?}");
            };
            assert_eq!(record.text, text);
        }
    }
    Ok(())
}
