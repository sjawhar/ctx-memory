//! A store built under an eligibility rule holds whole only what [`Keep`] keeps, notes every
//! other message by the window that holds it, and answers each read of a noted message as an
//! index that held every message whole does.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};

use super::{at, pointer, record, remove_scratch, scratch, window};
use crate::config::{DataDir, StateDir, TreeConfig};
use crate::eligibility::Eligibility;
use crate::record::Record;
use crate::store::{Keep, Store};

mod citations;
mod locks;
mod reads;
mod rules;
mod stuck;

/// A tree whose GitHub source names `example-person`, so a bot's comment that does not name the
/// person, and every commit, is dropped.
const RULE: &str = "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n";

/// The same rule for another person, `other-person`.
const OTHER_RULE: &str = "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"other-person\"\n";

const PERSON: &str = "github:example-org/tasks#7/comment/11";
const BOT: &str = "github:example-org/tasks#7/comment/13";
const COMMIT: &str = "github:example-org/tasks@0123456789abcdef0123456789abcdef01234567";
const ITEM: &str = "github:example-org/tasks#7";

fn rule(text: &str) -> Result<Eligibility> {
    Eligibility::configured(&toml::from_str::<TreeConfig>(text).context("parsing the rule")?)
}

/// What the rule of [`RULE`] keeps, and `cited`.
fn kept(cited: &[&str]) -> Result<Keep<'static>> {
    Ok(Keep::with(
        rule(RULE)?,
        cited.iter().map(|pointer| (*pointer).to_owned()).collect(),
    ))
}

/// A GitHub comment by `author`.
fn comment(pointer: &str, author: &str, text: &str) -> Record {
    let mut comment = record(pointer, text);
    comment.stream = "github:example-org/tasks".to_owned();
    comment.label = Some("comment".to_owned());
    comment.author = Some(author.to_owned());
    comment
}

/// The person's comment, a bot's, and a commit of the person's, in one window at 10:00, and the
/// bot's comment edited in a second window at 11:00 and seen unedited again in a third at 12:00.
fn share(data: &DataDir) -> Result<()> {
    let mut commit = comment(COMMIT, "ada", "fix the start");
    commit.label = Some("commit".to_owned());
    window(
        data,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(PERSON, "ada", "looks fine"),
            comment(BOT, "ci[bot]", "lint passed on every target"),
            commit,
        ],
    )?;
    window(
        data,
        "20261025T110000Z-0000",
        at(11),
        &[comment(
            BOT,
            "ci[bot]",
            "lint passed on every target, twice",
        )],
    )?;
    window(
        data,
        "20261025T120000Z-0000",
        at(12),
        &[comment(BOT, "ci[bot]", "lint passed on every target")],
    )
}

/// The store kept in `label` under `root`, loaded from the share in `root/data` holding whole
/// what `keep` keeps.
fn built(root: &Path, label: &str, keep: &Keep<'_>) -> Result<Store> {
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join(label));
    Store::load(&data, &state, keep)
}

/// The pointers of the record table, in rowid order, and of the noted messages, sorted.
fn tables(store: &Store) -> Result<(Vec<String>, Vec<String>)> {
    let whole = store
        .conn
        .prepare("SELECT pointer FROM record ORDER BY rowid")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let noted = store
        .conn
        .prepare("SELECT DISTINCT pointer FROM dropped ORDER BY pointer")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok((whole, noted))
}

/// Every message of the thread `key` the store holds, each one's newest version with its source
/// and the window that last delivered it, in source-time order, as an index holding every
/// message whole lists them: the messages [`Store::thread_held`] lists, and each one it counts as
/// dropped, read through [`Store::stored`]. It fails when the count is not the number of noted
/// messages it lists, so a thread read that misses or double-counts a note fails its test.
fn whole_thread(store: &Store, key: &str) -> Result<Vec<crate::store::Stored>> {
    let thread = store.thread_held(key)?;
    let mut messages = thread.held;
    let noted: Vec<String> = store
        .conn
        .prepare("SELECT DISTINCT pointer FROM dropped WHERE thread_key = ?1")?
        .query_map([key], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut counted = 0;
    for pointer in noted {
        if messages.iter().any(|held| held.record.pointer == pointer) {
            continue;
        }
        if let Some(stored) = store.stored(&pointer)? {
            if stored.record.thread_key() == key {
                messages.push(stored);
                counted += 1;
            }
        }
    }
    anyhow::ensure!(
        counted == thread.dropped,
        "thread {key} counts {} dropped messages and notes {counted} it does not list",
        thread.dropped
    );
    messages.sort_by(|left, right| {
        (left.record.ts, &left.record.pointer).cmp(&(right.record.ts, &right.record.pointer))
    });
    Ok(messages)
}

/// Each row of the record table but its rowid, in rowid order, as text.
fn rows(store: &Store) -> Result<Vec<String>> {
    Ok(store
        .conn
        .prepare(
            "SELECT pointer, version, scheme, source, stream, thread, thread_key, ts, fetched_at,
                    last_seen, json
             FROM record ORDER BY rowid",
        )?
        .query_map([], |row| {
            let mut text = Vec::new();
            for column in 0..11 {
                text.push(row.get::<_, Option<String>>(column)?.unwrap_or_default());
            }
            Ok(text.join("\u{1f}"))
        })?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

/// What every read of one pointer answers: `get`, `get_sourced`, `versions`, `thread` and
/// `thread_key_of`.
type Reads = (
    Option<String>,
    Option<String>,
    Vec<(DateTime<Utc>, String)>,
    Vec<String>,
    Option<String>,
);

fn reads(store: &Store, of: &str) -> Result<Reads> {
    let parsed = pointer(of)?;
    Ok((
        store.get(&parsed)?.map(|found| found.text),
        store
            .get_sourced(of)?
            .map(|(source, found)| format!("{source} {}", found.text)),
        store
            .versions(&parsed)?
            .into_iter()
            .map(|(fetched_at, found)| (fetched_at, found.text))
            .collect(),
        store
            .thread(&parsed)?
            .into_iter()
            .map(|found| found.text)
            .collect(),
        store.thread_key_of(of)?,
    ))
}

fn owned(pointers: &[&str]) -> Vec<String> {
    pointers
        .iter()
        .map(|pointer| (*pointer).to_owned())
        .collect()
}

/// The pointers of the thread `key`'s messages the store holds whole, and how many it notes.
fn thread_of(store: &Store, key: &str) -> Result<(Vec<String>, usize)> {
    let thread = store.thread_messages(key)?;
    Ok((
        thread
            .held
            .into_iter()
            .map(|(_, found)| found.pointer)
            .collect(),
        thread.dropped,
    ))
}

/// The reads of the records of the share's windows under `root` so far.
fn share_reads(root: &Path) -> usize {
    let windows = DataDir::new(root.join("data")).windows();
    [
        "20261025T100000Z-0000",
        "20261025T110000Z-0000",
        "20261025T120000Z-0000",
    ]
    .iter()
    .map(|id| {
        crate::windows::read_probe::reads_of(&windows.join(id), crate::windows::read_probe::RECORDS)
    })
    .sum()
}

fn stored_fields(stored: crate::store::Stored) -> Result<(String, Option<String>, String)> {
    Ok((
        stored.source,
        stored.window,
        serde_json::to_string(&stored.record)?,
    ))
}

/// The rows of the record table that hold versions of `of`, in rowid order, as [`rows`] gives
/// them.
fn rows_of(store: &Store, of: &str) -> Result<Vec<String>> {
    let prefix = format!("{of}\u{1f}");
    Ok(rows(store)?
        .into_iter()
        .filter(|row| row.starts_with(&prefix))
        .collect())
}
