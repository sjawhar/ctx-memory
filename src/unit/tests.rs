use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::{DateTime, TimeZone as _, Utc};

use super::{build, held, ContextAccess, Options, MAX_TOKENS};
use crate::config::DataDir;
use crate::context::Context;
use crate::ledger::{self, Entry, Outcome, ENTRY_VERSION};
use crate::record::Record;
use crate::store::{Keep, Store};
use crate::windows::read_probe::{reads_of, RECORDS};
use crate::windows::{Manifest, SourcedRecord, Status};

const ITEM: &str = "github:example-org/tasks#7";
const PERSON: &str = "github:example-org/tasks#7/comment/11";
const BOT: &str = "github:example-org/tasks#7/comment/13";
/// The thread of [`OTHER_PERSON`] and [`OTHER_BOT`], which the tree cites a message of.
const OTHER: &str = "github:example-org/tasks#9";
const OTHER_PERSON: &str = "github:example-org/tasks#9/comment/21";
const OTHER_BOT: &str = "github:example-org/tasks#9/comment/23";
/// The window of both people's comments.
const PEOPLE: &str = "20261025T100000Z-0000";
/// The window of the bot's comment in [`ITEM`], the newest window of that thread.
const BOT_HERE: &str = "20261025T110000Z-0000";
/// The window of the bot's comment in [`OTHER`].
const BOT_THERE: &str = "20261025T120000Z-0000";
/// A ledger entry's window later than every window of the share.
const LATER: &str = "20261025T230000Z-0000";

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

/// A GitHub comment by `author`, written at `hour`.
fn comment(pointer: &str, author: &str, text: &str, hour: u32) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: "github:example-org/tasks".to_owned(),
        ts: at(hour),
        label: Some("comment".to_owned()),
        author: Some(author.to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: text.to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: serde_json::Value::Null,
    }
}

/// Writes a completed window `id`, fetched at `hour`, holding `records` of the GitHub source.
fn window(data: &DataDir, id: &str, hour: u32, records: &[Record]) -> Result<()> {
    let dir = data.windows().join(id);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let manifest = Manifest {
        version: 1,
        window: id.to_owned(),
        generated_at: at(hour),
        window_end: at(hour),
        sources: BTreeMap::new(),
        warnings: Vec::new(),
        exit_status: Status::Ok,
        replay_of: None,
        replay_cohort: None,
    };
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let mut jsonl = Vec::new();
    for record in records {
        serde_json::to_writer(
            &mut jsonl,
            &SourcedRecord {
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

/// A tree at `root` whose rule drops a bot's comment that names nobody, with a record that
/// cites [`PERSON`] and [`OTHER_PERSON`]; the share of [`PEOPLE`], [`BOT_HERE`] and
/// [`BOT_THERE`]; and a ledger entry of [`ITEM`] at [`LATER`], so the newest window of the
/// thread's stored messages bounds what its unit covers.
fn tree(root: &Path) -> Result<DataDir> {
    std::fs::create_dir_all(root.join("questions"))?;
    std::fs::write(
        root.join("ctx.toml"),
        format!(
            "version = 1\nid = \"unit\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\n\
             kind = \"github\"\nperson_login = \"example-person\"\n",
            root.join("data").display()
        ),
    )?;
    std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    std::fs::write(
        root.join("questions/fix.md"),
        format!(
            "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: \
             {PERSON}\n---\nThe report is {OTHER_PERSON}.\n"
        ),
    )?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        PEOPLE,
        10,
        &[
            comment(PERSON, "ada", "the widget crashes on start", 10),
            comment(OTHER_PERSON, "ada", "the gears stall on start", 10),
        ],
    )?;
    window(
        &data,
        BOT_HERE,
        11,
        &[comment(BOT, "ci[bot]", "lint passed on every target", 11)],
    )?;
    window(
        &data,
        BOT_THERE,
        12,
        &[comment(OTHER_BOT, "ci[bot]", "deploy passed", 12)],
    )?;
    std::fs::create_dir_all(data.thread_ledger())?;
    ledger::write(
        &data,
        &Entry {
            version: ENTRY_VERSION,
            thread_key: ITEM.to_owned(),
            thread_version: "v".to_owned(),
            extractor_version: "x".to_owned(),
            covered_through: LATER.to_owned(),
            outcome: Outcome::Unchanged,
            commit: None,
            reason: None,
            by: "test".to_owned(),
            at: at(23),
        },
    )?;
    Ok(data)
}

fn scratch(label: &str) -> Result<PathBuf> {
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-unit-{label}-{}-{}",
        std::process::id(),
        line!()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

const OPTIONS: Options = Options {
    replay: false,
    max_tokens: MAX_TOKENS,
};

/// A unit build, a stamp's read of the thread and the test of whether a cited thread has a
/// unit of its own read no window for a message the reader's eligibility rule noted: that
/// rule drops it, so only its window counts, and the index's note holds the window. Each
/// answers as it does over an index that holds every message whole, including the newest
/// window, which only the bot's noted comment is in. Control: a read of that noted message
/// itself reads its window, so the probe sees such a read.
#[test]
fn a_unit_reads_no_window_for_a_message_the_readers_rule_drops() -> Result<()> {
    let root = scratch("dropped-reads")?;
    let result = (|| -> Result<()> {
        let data = tree(&root)?;
        let compact = Context::open_isolated(&root, &root.join("compact"))?;
        let whole = Context::open_isolated(&root, &root.join("whole"))?;
        drop(Store::rebuild(
            whole.data()?,
            whole.state()?,
            &Keep::everything(),
        )?);
        let store = Store::load(compact.data()?, compact.state()?, &Keep::of(&compact)?)?;
        assert_eq!(
            [
                store.thread_messages(ITEM)?.dropped,
                store.thread_messages(OTHER)?.dropped
            ],
            [1, 1],
            "control: the reader's rule noted each bot's comment"
        );
        let reads = || [BOT_HERE, BOT_THERE].map(|id| reads_of(&data.windows().join(id), RECORDS));
        let before = reads();
        let unit = build(&compact, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let stamp = held(&store, ITEM)?.context("the store holds the thread")?;
        let after = reads();
        drop(store.stored(BOT)?.context("the bot's comment is stored")?);
        let control = reads();

        let expected = build(&whole, ITEM, OPTIONS, ContextAccess::Withheld)?;
        let whole_store = Store::load(whole.data()?, whole.state()?, &Keep::of(&whole)?)?;
        let expected_stamp = held(&whole_store, ITEM)?.context("the whole index holds it")?;

        assert_eq!(
            after, before,
            "a window of a message the reader's rule drops was read"
        );
        assert!(
            control[0] > after[0],
            "control: a read of the noted message reads its window"
        );
        assert_eq!(
            serde_json::to_value(&unit)?,
            serde_json::to_value(&expected)?,
            "the unit differs from a whole index's"
        );
        assert_eq!(unit.covered_through.as_deref(), Some(BOT_HERE));
        assert!(
            unit.cited.iter().any(|cited| cited.pointer == OTHER_PERSON),
            "control: the unit gives the cited message of the other thread: {:?}",
            unit.cited
        );
        assert_eq!(
            (stamp.newest_window(), stamp.version(&compact)?),
            (
                expected_stamp.newest_window(),
                expected_stamp.version(&whole)?
            )
        );
        assert_eq!(stamp.newest_window(), Some(BOT_HERE));
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}

/// The first take gives what the caller was granted, and every later one withholds.
#[test]
fn a_taken_context_access_leaves_withheld_behind() {
    let mut access = ContextAccess::Read;
    assert!(matches!(access.take(), ContextAccess::Read));
    assert!(matches!(access.take(), ContextAccess::Withheld));
    assert!(matches!(access, ContextAccess::Withheld));
}
