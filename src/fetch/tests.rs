//! Unit tests for the fetch.

use std::collections::BTreeMap;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::{eligible_records, keep_under, window_records, WindowRecords};
use crate::config::{DataDir, StateDir, TreeConfig};
use crate::eligibility::Eligibility;
use crate::fetch_index::FetchIndex;
use crate::record::Record;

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
