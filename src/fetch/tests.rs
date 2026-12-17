//! Unit tests for the fetch.

use std::collections::BTreeMap;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::keep_under;
use super::log_only::{Said, SOURCE_FAILED, STREAM_FAILED};
use super::window_records::{eligible_records, window_records, WindowRecords};
use crate::config::{DataDir, StateDir, TreeConfig};
use crate::eligibility::Eligibility;
use crate::exclude::Exclusion;
use crate::fetch_index::FetchIndex;
use crate::record::Record;
use crate::source::SourceWarning;

/// The fetch asks whether it may still write before it saves the fetch index, and again once
/// the copy is written, immediately before the rename that puts it on the share. A copy that
/// lost the lease before the copy changes nothing on the share, not even the copy an earlier
/// save left; one that lost it during the copy leaves the share without its index; one that
/// held the lease throughout puts it there.
#[test]
fn saving_the_fetch_index_checks_the_lease_again_before_its_rename() -> Result<()> {
    // A directory of its own, made new: one another test run left or still uses is an error
    // here, never a result.
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-fetch-keep-lease-test-{}",
        std::process::id()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    let data = DataDir::new(root.join("data"));
    let leftover = root.join("data/fetch-index/index.sqlite3.4242.0123456789abcdef.tmp");
    let save = |run: &str, refuse: Option<&str>| -> Result<(Result<u64>, Vec<String>, bool)> {
        std::fs::create_dir_all(root.join("data/fetch-index"))?;
        std::fs::write(&leftover, b"a copy a killed save left")?;
        let index = FetchIndex::open(&data, &StateDir::new(root.join(run)))?;
        let mut asked = Vec::new();
        let saved = keep_under(index, &data, |before| {
            asked.push(before.to_owned());
            if refuse == Some(before) {
                bail!("the fetch lease was lost before {before}");
            }
            Ok(())
        });
        Ok((saved, asked, leftover.try_exists()?))
    };

    let (before_copy, asked_before, left_before) =
        save("lost-before", Some("keeping the fetch index"))?;
    let (during_copy, asked_during, _) = save("lost-during", Some("publishing the fetch index"))?;
    let kept_after_refusals = data.fetch_index().try_exists()?;
    let (held, asked_held, left_held) = save("held", None)?;
    let kept_when_held = data.fetch_index().is_file();
    std::fs::remove_dir_all(&root)?;

    assert!(before_copy.is_err(), "{before_copy:?}");
    assert_eq!(asked_before, ["keeping the fetch index"]);
    assert!(
        left_before,
        "a copy that lost the lease removed an earlier save's copy"
    );
    assert!(
        during_copy.is_err_and(|error| error.to_string().contains("lease was lost")),
        "a copy that lost the lease during the copy still saved"
    );
    assert_eq!(
        asked_during,
        ["keeping the fetch index", "publishing the fetch index"]
    );
    assert!(
        !kept_after_refusals,
        "a copy that lost the lease put its index on the share"
    );
    assert!(held.is_ok(), "{held:?}");
    assert_eq!(
        asked_held,
        ["keeping the fetch index", "publishing the fetch index"]
    );
    assert!(kept_when_held, "a copy that held the lease kept no index");
    assert!(
        !left_held,
        "a copy that held the lease left an earlier save's copy"
    );
    Ok(())
}

fn record(pointer: &str, label: &str, author: &str, raw: Value) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: "github:example-org/tasks".to_owned(),
        ts: DateTime::<Utc>::UNIX_EPOCH,
        label: Some(label.to_owned()),
        author: Some(author.to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: "a message".to_owned(),
        aliases: Vec::new(),
        context: false,
        raw,
    }
}

#[test]
fn eligible_records_drops_what_the_rule_refuses_and_counts_it() -> Result<()> {
    let config: TreeConfig = toml::from_str(concat!(
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
        "person_login = \"example-person\"\n"
    ))?;
    let rule = Eligibility::configured(&config)?;
    let (kept, refused) = eligible_records(
        vec![
            record(
                "github:example-org/tasks#7/comment/11",
                "comment",
                "ada",
                json!({"author_type": "User"}),
            ),
            record(
                "github:example-org/tasks#7/comment/12",
                "comment",
                "example-reviewer[bot]",
                json!({"author_type": "Bot"}),
            ),
            record(
                "github:example-org/tasks@d56570d",
                "commit",
                "ada",
                Value::Null,
            ),
        ],
        &rule,
    );
    assert_eq!(
        kept.iter()
            .map(|record| record.pointer.as_str())
            .collect::<Vec<_>>(),
        vec!["github:example-org/tasks#7/comment/11"]
    );
    assert_eq!(refused, 2);
    let (all, none) = eligible_records(kept, &Eligibility::off());
    assert_eq!((all.len(), none), (1, 0));
    Ok(())
}

/// A source that sends one version of a message twice in one fetch, as the GitHub source did
/// when its feed listed an issue twice, has it written to the window once, and its new copy is
/// kept over a context copy of the same version; the copies left out are counted by stream.
/// Control: a second version of a message, an edit, is written as well, and a fetch that sends
/// each record once counts none.
#[test]
fn window_records_writes_each_version_of_a_message_once() -> Result<()> {
    let comment = record(
        "github:example-org/tasks#7/comment/11",
        "comment",
        "ada",
        json!({"author_type": "User"}),
    );
    let mut edited = comment.clone();
    "a message, edited".clone_into(&mut edited.text);
    let parent = record(
        "github:example-org/tasks#7/comment/10",
        "comment",
        "ada",
        json!({"author_type": "User"}),
    );
    let mut parent_as_context = parent.clone();
    parent_as_context.context = true;
    let fetched = vec![
        comment.clone(),
        parent_as_context,
        comment.clone(),
        edited,
        parent,
    ];
    let WindowRecords {
        records,
        repeated,
        copies,
    } = window_records(&fetched, &vec![false; fetched.len()])?;
    let clean = window_records(fetched.get(..2).context("two records")?, &[false, false])?;

    assert_eq!(
        records
            .iter()
            .map(|record| (
                record.pointer.as_str(),
                record.text.as_str(),
                record.context
            ))
            .collect::<Vec<_>>(),
        vec![
            ("github:example-org/tasks#7/comment/11", "a message", false),
            (
                "github:example-org/tasks#7/comment/11",
                "a message, edited",
                false
            ),
            ("github:example-org/tasks#7/comment/10", "a message", false),
        ]
    );
    assert!(repeated.is_empty(), "{repeated:?}");
    assert_eq!(
        copies,
        BTreeMap::from([("github:example-org/tasks".to_owned(), 2)])
    );
    assert_eq!((clean.records.len(), clean.copies), (2, BTreeMap::new()));
    Ok(())
}

/// A warning as the session retains it.
fn retained(
    stream: Option<&str>,
    message: &str,
    about: Option<&str>,
    excluded: bool,
    detail: Option<&str>,
) -> SourceWarning {
    SourceWarning {
        stream: stream.map(str::to_owned),
        message: message.to_owned(),
        about: about.map(str::to_owned),
        excluded,
        detail: detail.map(str::to_owned),
    }
}

/// A built-in source's warning reaches the window in its own words, unless an exclusion
/// pattern names the item it is about, a pointer or the start of a stream's pointers, or the
/// source's own exclusions name it: then only the job log carries it, whole. Its detail, what a
/// server answered, reaches only the job log. Control: the same warnings about items no pattern
/// names reach the window.
#[test]
fn a_built_in_warning_reaches_the_window_unless_its_item_is_excluded() -> Result<()> {
    let exclusion = Exclusion::new(&["drive:1Secret*".to_owned(), "slack:C0SECRET/*".to_owned()])?;
    let warnings = [
        retained(
            Some("drive"),
            "drive:1Plan is a PDF",
            Some("drive:1Plan"),
            false,
            None,
        ),
        retained(
            Some("drive"),
            "drive:1Secret is a PDF",
            Some("drive:1Secret"),
            false,
            None,
        ),
        retained(
            None,
            "channel C0SECRET is archived",
            Some("slack:C0SECRET/"),
            false,
            None,
        ),
        retained(
            None,
            "channel C0OPEN is archived",
            Some("slack:C0OPEN/"),
            false,
            None,
        ),
        retained(None, "room !gone is not joined", None, true, None),
        retained(
            Some("drive"),
            "drive:1Plan could not be exported (Drive answered 403)",
            Some("drive:1Plan"),
            false,
            Some("drive:1Plan could not be exported (Drive answered 403: SYNTH-12 is restricted)"),
        ),
    ];
    let said = Said::warnings("drive", true, &warnings, &|_| true, &exclusion);
    assert_eq!(
        said.window,
        [
            "source drive stream drive: drive:1Plan is a PDF",
            "source drive: channel C0OPEN is archived",
            "source drive stream drive: drive:1Plan could not be exported (Drive answered 403)",
        ]
    );
    assert_eq!(
        said.log,
        [
            "ctx fetch: not in the window: source drive stream drive: warning: drive:1Secret is a PDF",
            "ctx fetch: not in the window: source drive: warning: channel C0SECRET is archived",
            "ctx fetch: not in the window: source drive: warning: room !gone is not joined",
            "ctx fetch: not in the window: source drive stream drive: warning: drive:1Plan could not be exported (Drive answered 403: SYNTH-12 is restricted)",
        ]
    );
    Ok(())
}

/// An external source's warning is its own words, which can name anything: the window counts
/// the warnings of each stream the source ended, and names no other stream a warning gives,
/// while the job log carries each warning whole, whatever it says beside its words. Control: a
/// built-in source's same warnings reach the window.
#[test]
fn an_external_sources_warnings_are_counted_in_the_window_and_said_in_the_job_log() {
    let warnings = [
        retained(
            Some("C0EXAMPLE01"),
            "skipped echo:C0EXAMPLE01/private",
            None,
            false,
            None,
        ),
        retained(
            Some("C0EXAMPLE01"),
            "skipped echo:C0EXAMPLE01/other",
            None,
            false,
            None,
        ),
        retained(
            Some("private-stream"),
            "a stream it never ended",
            None,
            false,
            None,
        ),
        retained(None, "of the source", None, false, None),
    ];
    let ended = |stream: &str| stream == "C0EXAMPLE01";
    let said = Said::warnings("echo", false, &warnings, &ended, &Exclusion::default());
    assert_eq!(
        said.window,
        [
            "source echo: 2 warning(s) in the source's own words, which only the fetch's standard error carries",
            "source echo stream C0EXAMPLE01: 2 warning(s) in the source's own words, which only the fetch's standard error carries",
        ]
    );
    assert_eq!(
        said.log,
        [
            "ctx fetch: not in the window: source echo stream C0EXAMPLE01: warning: skipped echo:C0EXAMPLE01/private",
            "ctx fetch: not in the window: source echo stream C0EXAMPLE01: warning: skipped echo:C0EXAMPLE01/other",
            "ctx fetch: not in the window: source echo stream private-stream: warning: a stream it never ended",
            "ctx fetch: not in the window: source echo: warning: of the source",
        ]
    );
    let built_in = Said::warnings("echo", true, &warnings, &ended, &Exclusion::default());
    assert_eq!(
        built_in.window.len(),
        warnings.len(),
        "{:?}",
        built_in.window
    );
    assert!(built_in.log.is_empty(), "{:?}", built_in.log);
}

/// An error's words come from wherever it arose, so the window says only that the stream or
/// the source failed, and the job log says why, once: a stream's error that its source's
/// failure gave it is the source's, said with the source. Control: a stream with no error has
/// none in the window either.
#[test]
fn an_error_is_a_fixed_line_in_the_window_and_said_once_in_the_job_log() {
    let mut said = Said::default();
    let failed = "accepting protocol line 2: record pointer other:C0/record is invalid";
    assert_eq!(
        said.error("echo", Some("C0"), Some(failed), Some(failed))
            .as_deref(),
        Some(STREAM_FAILED)
    );
    assert_eq!(
        said.error("echo", Some("C1"), Some("echo failure"), Some(failed))
            .as_deref(),
        Some(STREAM_FAILED)
    );
    assert_eq!(said.error("echo", Some("C2"), None, Some(failed)), None);
    assert_eq!(
        said.error("echo", None, Some(failed), None).as_deref(),
        Some(SOURCE_FAILED)
    );
    assert_eq!(said.error("echo", None, None, None), None);
    assert_eq!(
        said.log,
        [
            "ctx fetch: not in the window: source echo stream C1: error: echo failure",
            format!("ctx fetch: not in the window: source echo: error: {failed}").as_str(),
        ]
    );
}
