//! What a fetch leaves of a repository the deployment excludes, by GitHub's id of it or by a
//! pattern that names its every pointer.

use anyhow::{anyhow, Result};
use serde_json::Value;

use super::fixtures::{busy_issue, scratch, Busy};
use super::lag::{fetch_with, manifest_text};

/// A repository excluded by id reaches no window, under its name or in its List-ID. When its
/// Gmail List-ID is not excluded too, the job log names the repository and that List-ID, so the
/// deployment sees a rename, while the window's manifest and the fetch's answer, which the
/// ingest reads, give only its id. Control: with its List-ID declared, neither the manifest nor
/// the job log speaks of the List-ID.
#[test]
fn the_manifest_never_names_a_repository_excluded_by_id() -> Result<()> {
    for declared in [false, true] {
        let (api, _) = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        }
        .serve()?;
        let root = scratch(&format!("excluded-manifest-{declared}"))?;
        let mut environment = vec![("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "9000000001")];
        if declared {
            environment.push(("CTX_GMAIL_EXCLUDE_LIST_IDS", "busy.example-org.github.com"));
        }
        let output = fetch_with(
            api,
            &root,
            "2026-10-27T00:00:00Z",
            None,
            &["--content-net"],
            &environment,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        let manifest = manifest_text(&root, &output)?;

        let naming = [
            ("manifest.json", manifest.as_str()),
            ("stdout", stdout.as_ref()),
        ]
        .into_iter()
        .filter(|(_, text)| {
            text.contains("example-org/busy") || text.contains("busy.example-org.github.com")
        })
        .map(|(output, _)| output)
        .collect::<Vec<_>>();
        assert_eq!(
            naming,
            Vec::<&str>::new(),
            "declared {declared}: {manifest}\n{stdout}"
        );
        assert_eq!(
            manifest.contains("repository 9000000001"),
            !declared,
            "declared {declared}: {manifest}"
        );
        assert_eq!(
            stderr
                .lines()
                .any(|line| line.contains("example-org/busy now")
                    && line.contains("busy.example-org.github.com")),
            !declared,
            "declared {declared}: {stderr}"
        );
    }
    Ok(())
}

/// A repository whose every pointer a pattern of the deployment excludes,
/// `github:example-org/busy*`, is neither read nor named: no stream of the window, no warning of
/// a stream a spent budget held, nothing in the fetch's answer, and no request to it. Control:
/// with no pattern, the window's warning of the budget that held it names it.
#[test]
fn a_repository_a_pattern_excludes_wholly_is_neither_read_nor_named() -> Result<()> {
    for patterned in [false, true] {
        let (api, busy) = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        }
        .serve()?;
        let root = scratch(&format!("pattern-excluded-{patterned}"))?;
        let environment: &[(&str, &str)] = if patterned {
            &[("CTX_EXCLUDE", "github:example-org/busy*")]
        } else {
            &[]
        };
        let output = fetch_with(
            api,
            &root,
            "2026-10-27T00:00:00Z",
            Some(1),
            &[],
            environment,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        let manifest = manifest_text(&root, &output)?;
        let requests = busy
            .lock()
            .map_err(|_| anyhow!("the GitHub was poisoned"))?
            .requests
            .clone();
        if patterned {
            let naming = [
                ("manifest.json", manifest.as_str()),
                ("stdout", stdout.as_ref()),
            ]
            .into_iter()
            .filter(|(_, text)| text.contains("example-org/busy"))
            .map(|(output, _)| output)
            .collect::<Vec<_>>();
            assert_eq!(naming, Vec::<&str>::new(), "{manifest}\n{stdout}");
            assert!(
                !requests
                    .iter()
                    .any(|target| target.starts_with("/repos/example-org/busy")),
                "{requests:?}"
            );
        } else {
            let value: Value = serde_json::from_str(&manifest)?;
            let warned = value
                .get("warnings")
                .and_then(Value::as_array)
                .is_some_and(|warnings| {
                    warnings
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|warning| warning.contains("github:example-org/busy"))
                });
            assert!(warned, "{manifest}");
        }
    }
    Ok(())
}

/// A repository a pattern comes to exclude wholly keeps no cursor in the window, though
/// `cursors.json` holds the stream's cursor from before: a run whose listing GitHub refuses
/// does not declare it, though an earlier listing recorded its id, and a run whose listing
/// answers reads none of it; neither manifest names it, as a stream or in a cursor it used or
/// proposed, and the source's state forgets its id after each, so no later run declares it.
/// Control: the first run, with no pattern, names it, proposes its cursor and records its id.
#[test]
fn a_repository_a_pattern_comes_to_exclude_keeps_no_cursor_in_the_window() -> Result<()> {
    let (api, busy) = Busy {
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    }
    .serve()?;
    let root = scratch("pattern-comes-to-exclude")?;
    let pattern = [("CTX_EXCLUDE", "github:example-org/busy*")];
    let first = fetch_with(api, &root, "2026-10-27T00:00:00Z", None, &[], &[])?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_manifest: Value = serde_json::from_str(&manifest_text(&root, &first)?)?;
    assert!(
        first_manifest
            .pointer("/sources/github/streams/github:example-org~1busy/cursor_next")
            .and_then(Value::as_str)
            .is_some(),
        "{first_manifest}"
    );
    let cursors = std::fs::read_to_string(root.join("data/cursors.json"))?;
    assert!(cursors.contains("example-org/busy"), "{cursors}");
    let state = root.join("data/sources/github/state.json");
    let recorded = |state: &std::path::Path| -> Result<bool> {
        let state: Value = serde_json::from_str(&std::fs::read_to_string(state)?)?;
        Ok(state
            .get("ids")
            .and_then(Value::as_object)
            .is_some_and(|ids| ids.contains_key("github:example-org/busy")))
    };
    assert!(
        recorded(&state)?,
        "the first run records the repository's id"
    );

    for (run, refused) in [
        ("2026-10-27T01:00:00Z", true),
        ("2026-10-27T02:00:00Z", false),
    ] {
        busy.lock()
            .map_err(|_| anyhow!("the GitHub was poisoned"))?
            .refuse_listing = refused;
        let output = fetch_with(api, &root, run, None, &[], &pattern)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{run}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest = manifest_text(&root, &output)?;
        assert!(
            !manifest.contains("example-org/busy") && !stdout.contains("example-org/busy"),
            "refused {refused}: {manifest}\n{stdout}"
        );
        // The state forgets the id at once, even while the listing is refused, so no later
        // run declares the repository.
        assert!(
            !recorded(&state)?,
            "refused {refused}: the state still records the repository's id"
        );
    }
    Ok(())
}

/// The cursor a fetch was given reaches its window's manifest as `cursor_used`, so one written
/// before a pattern named the issue it resumes after is written there without that issue, as the
/// source holds it, and so is the cursor the source proposes. A cursor this build cannot read
/// reaches the manifest not at all: what it names cannot be told, and it can name an issue a
/// pattern names. Control: with no pattern, the manifest holds the cursor as given.
#[test]
fn the_manifest_holds_no_excluded_issue_in_the_cursor_a_fetch_used() -> Result<()> {
    let old = "feed=2026-10-26T12:00:00Z,issue=1@2026-10-01T00:00:00Z";
    let unreadable = "feed=2026-10-26T12:00:00Z,newfield=1@2026-10-01T00:00:00Z";
    for (label, given, patterned) in [
        ("plain", old, false),
        ("patterned", old, true),
        ("unreadable", unreadable, false),
    ] {
        let (api, _) = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        }
        .serve()?;
        let root = scratch(&format!("cursor-used-{patterned}"))?;
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            root.join("data/cursors.json"),
            serde_json::json!({"version": 1, "sources": {"github": {"github:example-org/busy": {
                "cursor": given, "window": "20261026T000000Z-0000"}}}})
            .to_string(),
        )?;
        let pattern = [("CTX_EXCLUDE", "github:example-org/busy#1")];
        let environment: &[(&str, &str)] = if patterned { &pattern } else { &[] };
        let output = fetch_with(
            api,
            &root,
            "2026-10-27T00:00:00Z",
            Some(1),
            &[],
            environment,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A cursor this build cannot read fails its stream, as a read of it does, and the
        // fetch's exit status says so.
        assert_eq!(
            output.status.success(),
            label != "unreadable",
            "{label}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest: Value = serde_json::from_str(&manifest_text(&root, &output)?)?;
        let used = manifest
            .pointer("/sources/github/streams/github:example-org~1busy/cursor_used")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match label {
            "patterned" => {
                let said = serde_json::to_string(&manifest)?;
                assert!(!said.contains("issue=1"), "{said}");
                assert_eq!(
                    used.as_deref(),
                    Some("feed=2026-10-26T12:00:00Z,past=1@2026-10-01T00:00:00Z"),
                    "{manifest}"
                );
            }
            "unreadable" => {
                let said = serde_json::to_string(&manifest)?;
                assert!(!said.contains("newfield=1"), "{said}");
                assert_eq!(used, None, "{manifest}");
            }
            _ => assert_eq!(used.as_deref(), Some(given), "{manifest}"),
        }
    }
    Ok(())
}

/// A stream given a cursor reads no backfill, whether or not this build can read the cursor, so
/// the fetch forgets the source's backfill start once the window is published: a cursor the
/// window does not hold, because what it names cannot be told, still counts as the one the
/// stream was given. Control: a cursor this build reads clears the start too.
#[test]
fn an_unreadable_cursor_does_not_hold_the_backfill_start() -> Result<()> {
    for (label, given) in [
        (
            "readable",
            "feed=2026-10-26T12:00:00Z,issue=1@2026-10-01T00:00:00Z",
        ),
        (
            "unreadable",
            "feed=2026-10-26T12:00:00Z,newfield=1@2026-10-01T00:00:00Z",
        ),
    ] {
        let (api, _) = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        }
        .serve()?;
        let root = scratch(&format!("backfill-start-{label}"))?;
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            root.join("data/cursors.json"),
            serde_json::json!({"version": 1, "sources": {"github": {"github:example-org/busy": {
                "cursor": given, "window": "20261026T000000Z-0000"}}}})
            .to_string(),
        )?;
        let output = fetch_with(api, &root, "2026-10-27T00:00:00Z", Some(1), &[], &[])?;
        let backfill: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("data/backfill.json"))?)?;
        assert!(
            backfill.pointer("/sources/github").is_none(),
            "{label}: {backfill}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}
