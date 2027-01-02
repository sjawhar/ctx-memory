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
    let none = vec![false; fetched.len()];
    let WindowRecords {
        records,
        repeated,
        copies,
        ..
    } = window_records(&fetched, &none, &none)?;
    let clean = window_records(
        fetched.get(..2).context("two records")?,
        &[false, false],
        &[false, false],
    )?;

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

/// The stream of the records the history tests fetch, and the pointers of an old pull request,
/// two of its reviews, a comment on it and another old item of the same repository.
const TASKS: &str = "github:example-org/tasks";
const PULL: &str = "github:example-org/tasks#40";
const APPROVAL: &str = "github:example-org/tasks#40/review/4001";
const BOT_REVIEW: &str = "github:example-org/tasks#40/review/4002";
const NEW_COMMENT: &str = "github:example-org/tasks#40/comment/4101";
const OTHER_ITEM: &str = "github:example-org/tasks#41";

/// A data directory and a state directory of their own, removed with it.
struct Share {
    root: std::path::PathBuf,
    data: DataDir,
    state: StateDir,
}

impl Share {
    fn new(label: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-fetch-{label}-test-{}",
            std::process::id()
        ));
        std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        let data = DataDir::new(root.join("data"));
        std::fs::create_dir_all(data.windows())?;
        Ok(Self {
            state: StateDir::new(root.join("state")),
            data,
            root,
        })
    }

    /// Publishes a completed window `id` in which the GitHub source delivered `records` as new.
    fn delivered(&self, id: &str, records: &[Record]) -> Result<()> {
        let dir = self.data.windows().join(id);
        std::fs::create_dir_all(&dir)?;
        let end = crate::windows::WindowId::parse(id)?.time()?;
        let manifest = crate::windows::Manifest {
            version: 1,
            window: id.to_owned(),
            generated_at: end,
            window_end: end,
            sources: BTreeMap::new(),
            warnings: Vec::new(),
            exit_status: crate::windows::Status::Ok,
            replay_of: None,
            replay_cohort: None,
        };
        std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
        let mut jsonl = Vec::new();
        for record in records {
            serde_json::to_writer(
                &mut jsonl,
                &crate::windows::SourcedRecord {
                    source: "github".to_owned(),
                    record: record.clone(),
                },
            )?;
            jsonl.push(b'\n');
        }
        std::fs::write(dir.join("records.jsonl"), jsonl)?;
        std::fs::write(dir.join("rendered.md"), b"# window\n")?;
        Ok(())
    }

    /// What the fetch keeps for its window of `records`, which the GitHub source sent naming
    /// `history` as written before their item is read from, given the windows of this share:
    /// the records, and the window's warnings.
    fn fetch(&self, records: Vec<Record>, history: &[&str]) -> Result<(Vec<Record>, Vec<String>)> {
        let config: TreeConfig = toml::from_str(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
        )?;
        let spec = config
            .sources
            .first()
            .context("the tree names its source")?;
        let mut index = FetchIndex::open(&self.data, &self.state)?;
        index.catch_up(&self.data)?;
        let outcome = crate::source::SourceOutcome {
            records,
            streams: BTreeMap::from([(
                TASKS.to_owned(),
                crate::source::StreamResult {
                    status: crate::source::StreamStatus::Ok,
                    cursor: Some("2026-10-27T00:00:00Z".to_owned()),
                    error: None,
                    stopped: false,
                },
            )]),
            warnings: Vec::new(),
            verbatim: None,
            error: None,
            unlisted: false,
            hello: true,
            history: history
                .iter()
                .map(|pointer| (*pointer).to_owned())
                .collect(),
        };
        let mut collected = super::collect::Collected::default();
        super::collect::collect_source_result(
            spec,
            super::sources::SourceRun {
                cursors: BTreeMap::new(),
                discovered: Vec::new(),
                outcome,
            },
            &mut collected,
            &self.data,
            &mut index,
            &Exclusion::default(),
            &Eligibility::off(),
        )?;
        Ok((
            collected
                .records
                .into_iter()
                .map(|sourced| sourced.record)
                .collect(),
            collected.warnings,
        ))
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A GitHub message at `pointer` with `text` and `label`.
fn message(pointer: &str, label: &str, text: &str) -> Record {
    let mut message = record(pointer, label, "ada", json!({"author_type": "User"}));
    text.clone_into(&mut message.text);
    message
}

/// Each record of a window as its pointer, and whether it is only context.
fn kept(records: &[Record]) -> Vec<(&str, bool)> {
    records
        .iter()
        .map(|record| (record.pointer.as_str(), record.context))
        .collect()
}

/// An old pull request whose only change is its deleted branch: the source sends its text and
/// its reviews as history, and the store holds none of them, so the window holds nothing of
/// it, and warns how many it left out.
#[test]
fn history_the_store_does_not_hold_is_not_stored_when_nothing_of_its_item_is_new() -> Result<()> {
    let share = Share::new("history-alone")?;
    let (records, warnings) = share.fetch(
        vec![
            message(PULL, "pull_request", "the pull request body"),
            message(APPROVAL, "APPROVED", "looks right"),
            message(BOT_REVIEW, "COMMENTED", "lint passed"),
        ],
        &[PULL, APPROVAL, BOT_REVIEW],
    )?;
    assert_eq!(kept(&records), []);
    assert!(
        warnings.iter().any(|warning| warning.contains(&format!(
            "stream {TASKS}: 3 message(s) were written before their item was read from"
        ))),
        "{warnings:?}"
    );
    Ok(())
}

/// An old pull request with one new comment: the comment arrives, and the text and the reviews
/// the store does not hold go beside it as context, so none of them is new. History of another
/// item, with nothing new of its own, is not stored.
#[test]
fn history_beside_a_new_message_of_its_item_is_context() -> Result<()> {
    let share = Share::new("history-context")?;
    let (records, _) = share.fetch(
        vec![
            message(PULL, "pull_request", "the pull request body"),
            message(APPROVAL, "APPROVED", "looks right"),
            message(BOT_REVIEW, "COMMENTED", "lint passed"),
            message(NEW_COMMENT, "comment", "is this still wanted?"),
            message(OTHER_ITEM, "issue", "an old issue"),
        ],
        &[PULL, APPROVAL, BOT_REVIEW, OTHER_ITEM],
    )?;
    assert_eq!(
        kept(&records),
        [
            (PULL, true),
            (APPROVAL, true),
            (BOT_REVIEW, true),
            (NEW_COMMENT, false)
        ]
    );
    Ok(())
}

/// A pull request the store holds that was merged with its text edited arrives as its changed
/// version, and the review the store never held goes beside it as context. Control: merged with
/// its text unchanged, it is delivered again unchanged and left out, as before this rule, since
/// a version is its text, title, label and author, not its state; with nothing new on the item,
/// the review is not stored either.
#[test]
fn a_stored_pull_request_merged_with_its_text_edited_arrives_as_changed() -> Result<()> {
    let share = Share::new("history-merged")?;
    share.delivered(
        "20261026T120000Z-0000",
        &[message(PULL, "pull_request", "the pull request body")],
    )?;
    let merged = |text: &str| {
        let mut pull = message(PULL, "pull_request", text);
        pull.raw = json!({"author_type": "User", "state": "closed"});
        pull
    };
    let fetched = |text: &str| {
        share.fetch(
            vec![
                merged(text),
                message(BOT_REVIEW, "COMMENTED", "lint passed"),
            ],
            &[PULL, BOT_REVIEW],
        )
    };

    let (edited, _) = fetched("the pull request body, as merged")?;
    let (unchanged, warnings) = fetched("the pull request body")?;

    assert_eq!(kept(&edited), [(PULL, false), (BOT_REVIEW, true)]);
    assert_eq!(
        edited.first().map(|pull| pull.text.as_str()),
        Some("the pull request body, as merged")
    );
    assert_eq!(kept(&unchanged), []);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("1 message(s) were delivered again unchanged")),
        "{warnings:?}"
    );
    Ok(())
}

/// A review the store holds that was dismissed arrives as its changed version, though it was
/// submitted before the item is read from, and the review the store never held goes beside it
/// as context. The pull request's text, which the store holds unchanged, is left out.
#[test]
fn a_stored_review_that_is_dismissed_arrives_as_changed() -> Result<()> {
    let share = Share::new("history-dismissed")?;
    share.delivered(
        "20261026T120000Z-0000",
        &[
            message(PULL, "pull_request", "the pull request body"),
            message(APPROVAL, "APPROVED", "looks right"),
        ],
    )?;
    let (records, _) = share.fetch(
        vec![
            message(PULL, "pull_request", "the pull request body"),
            message(APPROVAL, "DISMISSED", "looks right"),
            message(BOT_REVIEW, "COMMENTED", "lint passed"),
        ],
        &[PULL, APPROVAL, BOT_REVIEW],
    )?;
    assert_eq!(kept(&records), [(APPROVAL, false), (BOT_REVIEW, true)]);
    assert_eq!(
        records.first().and_then(|review| review.label.as_deref()),
        Some("DISMISSED")
    );
    Ok(())
}
